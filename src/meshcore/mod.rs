//! Bridge between the radio scheduler and a MeshCore host (openhop_repeater)
//! speaking the MeshCore KISS modem protocol over a pty.

pub mod kiss;
pub mod modem;
pub mod pty;

use std::path::PathBuf;
use std::sync::Arc;

use anyhow::{Context, Result};
use serde::Deserialize;
use tokio::sync::{mpsc, oneshot};
use tracing::{info, warn};

use crate::radio::ModemConfig;
use crate::scheduler::{NoiseFloor, ProfileId, RxFrame, TxOutcome, TxRequest};
use modem::{Modem, Out, Readings};

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MeshCoreConfig {
    /// Name of the modem profile to use.
    #[serde(default = "default_profile")]
    pub profile: String,
    /// Symlink to the pty, for the host's serial `port` setting.
    #[serde(default = "default_link")]
    pub link: PathBuf,
    /// Group given access to the pty. openhop's installer runs it as user
    /// `repeater` in `dialout`, the usual group for serial ports.
    #[serde(default = "default_group")]
    pub group: Option<String>,
    #[serde(default = "default_mode")]
    pub mode: u32,
}

fn default_profile() -> String {
    "meshcore".into()
}
fn default_link() -> PathBuf {
    "/run/mesh-proxy/meshcore-kiss".into()
}
fn default_group() -> Option<String> {
    Some("dialout".into())
}
fn default_mode() -> u32 {
    0o660
}

/// Frames waiting for a slow (or absent) host before new ones are dropped.
const HOST_QUEUE: usize = 64;

pub struct Bridge {
    cfg: MeshCoreConfig,
    profile: ProfileId,
    modem: Modem,
    noise: Arc<NoiseFloor>,
    no_tx: bool,
    pty: Arc<pty::Pty>,
}

/// MeshCore packet header: route type in bits 0-1, payload type in bits 2-5.
fn describe(data: &[u8]) -> (u8, u8) {
    let h = data.first().copied().unwrap_or(0);
    (h & 0x03, (h >> 2) & 0x0F)
}

impl Bridge {
    pub fn new(
        cfg: MeshCoreConfig,
        profile: ProfileId,
        modem: &ModemConfig,
        tx_power_dbm: i8,
        noise: Arc<NoiseFloor>,
        no_tx: bool,
    ) -> Result<Self> {
        // Opened here so the link exists as soon as the bridge does (and
        // serve can tell systemd it is ready). Needs a tokio runtime.
        let pty = Arc::new(pty::Pty::open(
            &cfg.link,
            &pty::Access {
                group: cfg.group.clone(),
                mode: cfg.mode,
            },
        )?);
        Ok(Self {
            cfg,
            profile,
            modem: Modem::new(modem.clone(), tx_power_dbm),
            noise,
            no_tx,
            pty,
        })
    }

    fn readings(&self) -> Readings {
        let round = |v: f32| v.round() as i16;
        Readings {
            noise_floor_dbm: self.noise.floor_dbm(self.profile).map(round),
            current_rssi_dbm: self.noise.last_dbm(self.profile).map(round),
            channel_busy: false,
        }
    }

    pub async fn run(
        mut self,
        mut air_rx: mpsc::UnboundedReceiver<RxFrame>,
        radio_tx: mpsc::UnboundedSender<TxRequest>,
    ) -> Result<()> {
        let pty = self.pty.clone();
        info!(
            link = %self.cfg.link.display(),
            pty = %pty.slave_path().display(),
            no_tx = self.no_tx,
            "meshcore KISS modem up"
        );

        let (host_tx, mut host_rx) = mpsc::channel::<Vec<u8>>(HOST_QUEUE);
        let mut writer = {
            let pty = pty.clone();
            tokio::spawn(async move {
                while let Some(bytes) = host_rx.recv().await {
                    pty.write_all(&bytes).await?;
                }
                anyhow::Ok(())
            })
        };
        let to_host = |bytes: Vec<u8>| {
            if host_tx.try_send(bytes).is_err() {
                warn!("KISS host not reading; dropping a frame");
            }
        };

        let (done_tx, mut done_rx) = mpsc::unbounded_channel::<bool>();
        let mut decoder = kiss::Decoder::default();
        let mut buf = vec![0u8; 1024];
        loop {
            tokio::select! {
                frame = air_rx.recv() => {
                    let Some(f) = frame else { break };
                    let (route, ptype) = describe(&f.data);
                    info!(len = f.data.len(), route, ptype, rssi = f.rssi_dbm, snr = f.snr_db, "air -> meshcore host");
                    to_host(self.modem.on_air(&f.data, f.rssi_dbm, f.snr_db));
                }
                n = pty.read(&mut buf) => {
                    let n = n.context("reading pty")?;
                    for frame in decoder.push(&buf[..n]) {
                        let readings = self.readings();
                        for out in self.modem.on_host_frame(&frame, &readings) {
                            match out {
                                Out::Reply(bytes) => to_host(bytes),
                                Out::Transmit(data) => self.transmit(data, &radio_tx, &done_tx),
                            }
                        }
                    }
                }
                ok = done_rx.recv() => {
                    let Some(ok) = ok else { break };
                    to_host(self.modem.tx_done(ok));
                }
                r = &mut writer => {
                    return r.context("pty writer panicked")?.context("writing pty");
                }
            }
        }
        // Wait for the writer to drop its handle so the pty (and link) go away.
        writer.abort();
        let _ = writer.await;
        Ok(())
    }

    fn transmit(
        &self,
        data: Vec<u8>,
        radio_tx: &mpsc::UnboundedSender<TxRequest>,
        done_tx: &mpsc::UnboundedSender<bool>,
    ) {
        let (route, ptype) = describe(&data);
        let len = data.len();
        if self.no_tx {
            info!(len, route, ptype, "would transmit (--no-tx)");
            let _ = done_tx.send(true);
            return;
        }
        info!(len, route, ptype, "meshcore host -> air");
        let (done, done_rx) = oneshot::channel();
        let req = TxRequest {
            profile: self.profile,
            data,
            done: Some(done),
        };
        if radio_tx.send(req).is_err() {
            warn!("radio scheduler gone");
            let _ = done_tx.send(false);
            return;
        }
        let done_tx = done_tx.clone();
        tokio::spawn(async move {
            let ok = match done_rx.await {
                Ok(TxOutcome::Sent { airtime }) => {
                    info!(len, ?airtime, "meshcore transmitted");
                    true
                }
                Ok(other) => {
                    warn!(len, ?other, "meshcore transmit failed");
                    false
                }
                Err(_) => false,
            };
            let _ = done_tx.send(ok);
        });
    }
}

#[cfg(test)]
mod tests {
    use std::io::{Read, Write};
    use std::time::Duration;

    use super::*;
    use crate::config::Config;

    fn read_frames(
        host: &std::fs::File,
        n: usize,
    ) -> impl std::future::Future<Output = Vec<Vec<u8>>> {
        let mut f = host.try_clone().unwrap();
        let read = tokio::task::spawn_blocking(move || {
            let mut d = kiss::Decoder::default();
            let mut out = Vec::new();
            let mut buf = [0u8; 256];
            while out.len() < n {
                let k = f.read(&mut buf).unwrap();
                out.extend(d.push(&buf[..k]));
            }
            out
        });
        async move {
            tokio::time::timeout(Duration::from_secs(5), read)
                .await
                .expect("host read timed out")
                .unwrap()
        }
    }

    #[tokio::test]
    async fn host_session_over_pty() {
        let cfg = Config::parse(include_str!("../../mesh-proxy.toml.example")).unwrap();
        let dir = std::env::temp_dir().join(format!("mesh-proxy-bridge-{}", std::process::id()));
        let kiss_cfg = MeshCoreConfig {
            profile: "meshcore".into(),
            link: dir.join("kiss"),
            group: None,
            mode: 0o600,
        };
        let noise = Arc::new(NoiseFloor::new(1));
        let bridge = Bridge::new(
            kiss_cfg.clone(),
            0,
            cfg.profile("meshcore").unwrap(),
            22,
            noise,
            false,
        )
        .unwrap();
        let (air_tx, air_rx) = mpsc::unbounded_channel();
        let (radio_tx, mut radio_rx) = mpsc::unbounded_channel();
        let task = tokio::spawn(bridge.run(air_rx, radio_tx));
        while std::fs::symlink_metadata(&kiss_cfg.link).is_err() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        let mut host = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&kiss_cfg.link)
            .unwrap();

        host.write_all(&kiss::encode(0x06, &[0x17])).unwrap();
        assert_eq!(read_frames(&host, 1).await, vec![vec![0x06, 0x97]]);

        host.write_all(&kiss::encode(0x00, &[0x11, 0xC0])).unwrap();
        let req = radio_rx.recv().await.unwrap();
        assert_eq!((req.profile, req.data.as_slice()), (0, &[0x11, 0xC0][..]));
        req.done
            .unwrap()
            .send(TxOutcome::Sent {
                airtime: Duration::from_millis(50),
            })
            .unwrap();
        assert_eq!(read_frames(&host, 1).await, vec![vec![0x06, 0xF8, 0x01]]);

        air_tx
            .send(RxFrame {
                profile: 0,
                data: vec![0x15, 1, 2],
                rssi_dbm: -80.0,
                snr_db: 6.0,
            })
            .unwrap();
        assert_eq!(
            read_frames(&host, 2).await,
            vec![vec![0x00, 0x15, 1, 2], vec![0x06, 0xF9, 24, (-80i8) as u8]]
        );

        drop(air_tx);
        task.await.unwrap().unwrap();
        assert!(std::fs::symlink_metadata(&kiss_cfg.link).is_err());
        std::fs::remove_dir(&dir).unwrap();
    }
}
