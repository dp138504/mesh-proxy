//! A pseudo-terminal that looks like a serial KISS modem to the host, with a
//! stable symlink to its (changing) /dev/pts path.

use std::io;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, OwnedFd, RawFd};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use nix::fcntl::{fcntl, open, FcntlArg, OFlag};
use nix::pty::{grantpt, posix_openpt, ptsname_r, unlockpt, PtyMaster};
use nix::sys::stat::{fchmod, Mode};
use nix::sys::termios::{cfmakeraw, tcgetattr, tcsetattr, SetArg};
use nix::unistd::{fchown, Group};
use tokio::io::unix::AsyncFd;
use tracing::warn;

struct Master(PtyMaster);

impl AsRawFd for Master {
    fn as_raw_fd(&self) -> RawFd {
        self.0.as_raw_fd()
    }
}

impl AsFd for Master {
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.0.as_fd()
    }
}

/// Who may open the slave (the host usually runs as another user).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Access {
    /// Group to own the slave; `None` keeps the kernel's default (tty).
    pub group: Option<String>,
    pub mode: u32,
}

pub struct Pty {
    master: AsyncFd<Master>,
    /// Held open so the master never reads EIO while no host is attached,
    /// and so the slave's raw termios settings persist across host reopens.
    _slave: OwnedFd,
    slave_path: PathBuf,
    link: PathBuf,
}

impl Pty {
    /// Open a pty in raw mode and point `link` at its slave.
    pub fn open(link: &Path, access: &Access) -> Result<Self> {
        let master = posix_openpt(OFlag::O_RDWR | OFlag::O_NOCTTY).context("posix_openpt")?;
        grantpt(&master).context("grantpt")?;
        unlockpt(&master).context("unlockpt")?;
        let slave_path = PathBuf::from(ptsname_r(&master).context("ptsname")?);
        let slave = open(&slave_path, OFlag::O_RDWR | OFlag::O_NOCTTY, Mode::empty())
            .with_context(|| format!("opening {}", slave_path.display()))?;
        // Raw before anyone else opens it: with ECHO on, everything we write
        // would be echoed straight back to us.
        let mut t = tcgetattr(&slave)?;
        cfmakeraw(&mut t);
        tcsetattr(&slave, SetArg::TCSANOW, &t)?;

        if let Some(name) = &access.group {
            let group =
                Group::from_name(name)?.with_context(|| format!("no group named {name:?}"))?;
            fchown(&slave, None, Some(group.gid))
                .with_context(|| format!("giving {} to group {name}", slave_path.display()))?;
        }
        fchmod(&slave, Mode::from_bits_truncate(access.mode))
            .with_context(|| format!("chmod {:o} {}", access.mode, slave_path.display()))?;

        let flags = OFlag::from_bits_retain(fcntl(&master, FcntlArg::F_GETFL)?);
        fcntl(&master, FcntlArg::F_SETFL(flags | OFlag::O_NONBLOCK))?;

        if let Some(dir) = link.parent() {
            std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
        }
        match std::fs::remove_file(link) {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e).with_context(|| format!("removing {}", link.display())),
        }
        std::os::unix::fs::symlink(&slave_path, link)
            .with_context(|| format!("linking {} -> {}", link.display(), slave_path.display()))?;

        // SAFETY: `Master` owns the fd and always returns that same fd.
        let master = unsafe { AsyncFd::register(Master(master)) }
            .map_err(|e| anyhow::anyhow!("registering pty with tokio: {e}"))?;
        Ok(Self {
            master,
            _slave: slave,
            slave_path,
            link: link.to_owned(),
        })
    }

    pub fn slave_path(&self) -> &Path {
        &self.slave_path
    }

    pub async fn read(&self, buf: &mut [u8]) -> io::Result<usize> {
        loop {
            let mut guard = self.master.readable().await?;
            match guard.try_io(|m| nix::unistd::read(m.get_ref(), buf).map_err(io::Error::from)) {
                Ok(r) => return r,
                Err(_would_block) => continue,
            }
        }
    }

    /// Write all of `bytes`, waiting while the host isn't draining the pty.
    pub async fn write_all(&self, mut bytes: &[u8]) -> io::Result<()> {
        while !bytes.is_empty() {
            let mut guard = self.master.writable().await?;
            match guard.try_io(|m| nix::unistd::write(m.get_ref(), bytes).map_err(io::Error::from))
            {
                Ok(Ok(n)) => bytes = &bytes[n..],
                Ok(Err(e)) => return Err(e),
                Err(_would_block) => continue,
            }
        }
        Ok(())
    }
}

impl Drop for Pty {
    fn drop(&mut self) {
        // Only remove the link if it is still ours.
        if std::fs::read_link(&self.link).is_ok_and(|t| t == self.slave_path) {
            if let Err(e) = std::fs::remove_file(&self.link) {
                warn!("removing {}: {e}", self.link.display());
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::io::{Read, Write};

    use super::*;

    #[tokio::test]
    async fn bytes_flow_both_ways_through_the_link() {
        let dir = std::env::temp_dir().join(format!("mesh-proxy-pty-{}", std::process::id()));
        let link = dir.join("kiss");
        let group = Group::from_gid(nix::unistd::getgid()).unwrap().unwrap();
        let access = Access {
            group: Some(group.name.clone()),
            mode: 0o600,
        };
        let pty = Pty::open(&link, &access).unwrap();
        let meta = std::fs::metadata(pty.slave_path()).unwrap();
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        assert_eq!(meta.permissions().mode() & 0o777, 0o600);
        assert_eq!(meta.gid(), group.gid.as_raw());
        assert_eq!(std::fs::read_link(&link).unwrap(), pty.slave_path());

        let mut host = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&link)
            .unwrap();
        // Bytes that a cooked tty would mangle (CR, ^C, ^D, FEND).
        let wire = [0xC0, 0x00, b'\r', 0x03, 0x04, b'\n', 0xC0];
        pty.write_all(&wire).await.unwrap();
        let mut got = [0u8; 7];
        host.read_exact(&mut got).unwrap();
        assert_eq!(got, wire);

        host.write_all(&wire).unwrap();
        let mut buf = [0u8; 16];
        let mut n = 0;
        while n < wire.len() {
            n += pty.read(&mut buf[n..]).await.unwrap();
        }
        assert_eq!(&buf[..n], wire);

        drop(host);
        drop(pty);
        assert!(std::fs::symlink_metadata(&link).is_err(), "link removed");
        std::fs::remove_dir(&dir).unwrap();
    }
}
