//! Bridge between the radio scheduler and meshtasticd's UDP multicast.

pub mod ota;
pub mod proto;
pub mod relay;
pub mod udp;

use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::time::{Duration, Instant};

use anyhow::Result;
use prost::Message;
use serde::Deserialize;
use tokio::sync::mpsc;
use tracing::{debug, info, warn};

use crate::radio::ModemConfig;
use crate::scheduler::{ProfileId, RxFrame, TxOutcome, TxRequest};
use proto::{MeshPacket, PayloadVariant};
use relay::{AirAction, Ticket, Tracker, UdpAction};

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MeshtasticConfig {
    /// Name of the modem profile to use.
    #[serde(default = "default_profile")]
    pub profile: String,
    #[serde(default = "default_group")]
    pub group: Ipv4Addr,
    #[serde(default = "default_port")]
    pub port: u16,
    /// Address of the interface to join the group on (0.0.0.0 = default route).
    #[serde(default = "default_interface")]
    pub interface: Ipv4Addr,
    /// Only accept datagrams from these addresses (empty = any). Anyone who
    /// can reach the group could otherwise put packets on air.
    #[serde(default)]
    pub allowed_sources: Vec<IpAddr>,
    /// meshtasticd's node number; learned from its traffic if unset.
    pub node_num: Option<u32>,
}

fn default_profile() -> String {
    "meshtastic".into()
}
fn default_group() -> Ipv4Addr {
    Ipv4Addr::new(224, 0, 0, 69)
}
fn default_port() -> u16 {
    4403
}
fn default_interface() -> Ipv4Addr {
    Ipv4Addr::UNSPECIFIED
}

/// A delayed send coming due.
struct Due {
    frame: Vec<u8>,
    ticket: Ticket,
    from: u32,
    id: u32,
}

pub struct Bridge {
    cfg: MeshtasticConfig,
    profile: ProfileId,
    slot: Duration,
    no_tx: bool,
}

impl Bridge {
    pub fn new(
        cfg: MeshtasticConfig,
        profile: ProfileId,
        modem: &ModemConfig,
        no_tx: bool,
    ) -> Self {
        Self {
            slot: relay::slot_time(modem),
            cfg,
            profile,
            no_tx,
        }
    }

    pub async fn run(
        self,
        mut air_rx: mpsc::UnboundedReceiver<RxFrame>,
        radio_tx: mpsc::UnboundedSender<TxRequest>,
    ) -> Result<()> {
        let sock = udp::open(self.cfg.group, self.cfg.port, self.cfg.interface)?;
        let dest = SocketAddr::from((self.cfg.group, self.cfg.port));
        info!(group = %self.cfg.group, port = self.cfg.port, no_tx = self.no_tx, "meshtastic bridge up");
        let mut tracker = Tracker::new(self.cfg.node_num);
        let mut sent = udp::SentFilter::default();
        let (due_tx, mut due_rx) = mpsc::unbounded_channel::<Due>();
        let mut prune = tokio::time::interval(Duration::from_secs(60));
        let mut buf = vec![0u8; 2048];
        loop {
            tokio::select! {
                frame = air_rx.recv() => {
                    let Some(frame) = frame else { return Ok(()) };
                    self.on_air(&frame, &mut tracker, &sock, dest, &mut sent).await;
                }
                res = sock.recv_from(&mut buf) => {
                    let (n, src) = res?;
                    let now = Instant::now();
                    let datagram = &buf[..n];
                    if sent.is_echo(datagram, now) {
                        continue;
                    }
                    if !udp::source_allowed(&self.cfg.allowed_sources, &src) {
                        debug!(%src, "ignoring datagram from disallowed source");
                        continue;
                    }
                    self.on_udp(datagram, &mut tracker, &due_tx, now);
                }
                due = due_rx.recv() => {
                    let Some(due) = due else { continue };
                    self.on_due(due, &tracker, &radio_tx);
                }
                _ = prune.tick() => tracker.prune(Instant::now()),
            }
        }
    }

    async fn on_air(
        &self,
        frame: &RxFrame,
        tracker: &mut Tracker,
        sock: &tokio::net::UdpSocket,
        dest: SocketAddr,
        sent: &mut udp::SentFilter,
    ) {
        let p = match ota::frame_to_packet(&frame.data, frame.snr_db, frame.rssi_dbm) {
            Ok(p) => p,
            Err(e) => {
                warn!("dropping malformed Meshtastic frame: {e:#}");
                return;
            }
        };
        let action = tracker.on_air(&p, Instant::now());
        info!(
            from = format!("!{:08x}", p.from),
            id = format!("{:#010x}", p.id),
            hop = format!("{}/{}", p.hop_limit, p.hop_start),
            snr = frame.snr_db,
            ?action,
            "air -> meshtasticd"
        );
        if action == AirAction::OwnEcho {
            return;
        }
        let datagram = p.encode_to_vec();
        sent.record(&datagram, Instant::now());
        if let Err(e) = sock.send_to(&datagram, dest).await {
            warn!("UDP send failed: {e}");
        }
    }

    fn on_udp(
        &self,
        datagram: &[u8],
        tracker: &mut Tracker,
        due_tx: &mpsc::UnboundedSender<Due>,
        now: Instant,
    ) {
        let p = match MeshPacket::decode(datagram) {
            Ok(p) => p,
            Err(e) => {
                debug!("undecodable datagram: {e}");
                return;
            }
        };
        if !matches!(p.payload_variant, Some(PayloadVariant::Encrypted(_))) {
            debug!(id = p.id, "ignoring non-encrypted packet");
            return;
        }
        let frame = match ota::packet_to_frame(&p) {
            Ok(f) => f,
            Err(e) => {
                warn!("cannot frame packet from meshtasticd: {e:#}");
                return;
            }
        };
        let known = tracker.local_node();
        let action = tracker.on_udp(&p, self.slot, now, &mut rand::rng());
        if known.is_none() {
            if let Some(n) = tracker.local_node() {
                info!(
                    node = format!("!{n:08x}"),
                    "learned meshtasticd node number"
                );
            }
        }
        info!(
            from = format!("!{:08x}", p.from),
            id = format!("{:#010x}", p.id),
            hop = format!("{}/{}", p.hop_limit, p.hop_start),
            relay = p.transport_mechanism == proto::TRANSPORT_MULTICAST_UDP,
            ?action,
            "meshtasticd -> air"
        );
        if let UdpAction::Send { delay, ticket } = action {
            let due_tx = due_tx.clone();
            let due = Due {
                frame,
                ticket,
                from: p.from,
                id: p.id,
            };
            tokio::spawn(async move {
                tokio::time::sleep(delay).await;
                let _ = due_tx.send(due);
            });
        }
    }

    fn on_due(&self, due: Due, tracker: &Tracker, radio_tx: &mpsc::UnboundedSender<TxRequest>) {
        let tag = (format!("!{:08x}", due.from), format!("{:#010x}", due.id));
        if let Err(why) = tracker.still_wanted(&due.ticket) {
            info!(from = tag.0, id = tag.1, why, "cancelled send");
            return;
        }
        if self.no_tx {
            info!(
                from = tag.0,
                id = tag.1,
                len = due.frame.len(),
                "would transmit (--no-tx)"
            );
            return;
        }
        let (done, done_rx) = tokio::sync::oneshot::channel();
        let req = TxRequest {
            profile: self.profile,
            data: due.frame,
            done: Some(done),
        };
        if radio_tx.send(req).is_err() {
            warn!("radio scheduler gone");
            return;
        }
        tokio::spawn(async move {
            match done_rx.await {
                Ok(TxOutcome::Sent { airtime }) => {
                    info!(from = tag.0, id = tag.1, ?airtime, "transmitted")
                }
                Ok(other) => warn!(from = tag.0, id = tag.1, ?other, "transmit failed"),
                Err(_) => warn!(from = tag.0, id = tag.1, "scheduler dropped request"),
            }
        });
    }
}
