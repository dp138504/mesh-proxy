//! meshtasticd's UDP "mesh over LAN" multicast socket.

use std::collections::VecDeque;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use socket2::{Domain, Protocol, Socket, Type};
use tokio::net::UdpSocket;

pub fn open(group: Ipv4Addr, port: u16, interface: Ipv4Addr) -> Result<UdpSocket> {
    let s = Socket::new(Domain::IPV4, Type::DGRAM, Some(Protocol::UDP))?;
    // meshtasticd binds the same port with SO_REUSEADDR/SO_REUSEPORT.
    s.set_reuse_address(true)?;
    s.set_reuse_port(true)?;
    s.bind(&SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, port).into())
        .with_context(|| format!("binding UDP port {port}"))?;
    s.join_multicast_v4(&group, &interface)
        .with_context(|| format!("joining {group} on {interface}"))?;
    if !interface.is_unspecified() {
        s.set_multicast_if_v4(&interface)?;
    }
    // Loop must be on so meshtasticd on this host sees what we send.
    s.set_multicast_loop_v4(true)?;
    s.set_multicast_ttl_v4(1)?;
    s.set_nonblocking(true)?;
    Ok(UdpSocket::from_std(s.into())?)
}

/// Remembers datagrams we sent, so their looped-back copies can be ignored.
#[derive(Debug, Default)]
pub struct SentFilter {
    recent: VecDeque<(u64, Instant)>,
}

const SENT_MEMORY: Duration = Duration::from_secs(5);

fn digest(b: &[u8]) -> u64 {
    let mut h = DefaultHasher::new();
    b.hash(&mut h);
    h.finish()
}

impl SentFilter {
    pub fn record(&mut self, datagram: &[u8], now: Instant) {
        self.expire(now);
        self.recent.push_back((digest(datagram), now));
    }

    /// True (and forgets it) if `datagram` is one of ours coming back.
    pub fn is_echo(&mut self, datagram: &[u8], now: Instant) -> bool {
        self.expire(now);
        let d = digest(datagram);
        if let Some(i) = self.recent.iter().position(|(h, _)| *h == d) {
            self.recent.remove(i);
            true
        } else {
            false
        }
    }

    fn expire(&mut self, now: Instant) {
        while self
            .recent
            .front()
            .is_some_and(|(_, t)| now.duration_since(*t) > SENT_MEMORY)
        {
            self.recent.pop_front();
        }
    }
}

pub fn source_allowed(allowed: &[std::net::IpAddr], src: &SocketAddr) -> bool {
    allowed.is_empty() || allowed.contains(&src.ip())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn echo_filter_matches_once_and_expires() {
        let mut f = SentFilter::default();
        let t0 = Instant::now();
        f.record(b"abc", t0);
        assert!(!f.is_echo(b"abd", t0));
        assert!(f.is_echo(b"abc", t0));
        assert!(!f.is_echo(b"abc", t0), "only the first copy is ours");
        f.record(b"xyz", t0);
        assert!(!f.is_echo(b"xyz", t0 + SENT_MEMORY + Duration::from_secs(1)));
    }

    #[test]
    fn source_filter() {
        let src: SocketAddr = "10.0.0.5:4403".parse().unwrap();
        assert!(source_allowed(&[], &src));
        assert!(source_allowed(&["10.0.0.5".parse().unwrap()], &src));
        assert!(!source_allowed(&["10.0.0.6".parse().unwrap()], &src));
    }
}
