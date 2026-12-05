//! What to do with packets moving between the air and meshtasticd.
//!
//! meshtasticd sends to UDP immediately, without the contention delay its
//! LoRa path would apply, and it drops neighbours' rebroadcasts of its own
//! packets (they carry its node number as `from`), so it never sees implicit
//! ACKs. This module restores both behaviours, following the firmware's
//! `RadioInterface::getTxDelayMsec[Weighted]` and
//! `FloodingRouter::perhapsCancelDupe`.

use std::collections::HashMap;
use std::time::{Duration, Instant};

use rand::RngExt;

use super::proto::{MeshPacket, TRANSPORT_MULTICAST_UDP};
use crate::radio::ModemConfig;

const CW_MIN: u32 = 3;
const CW_MAX: u32 = 8;
const SNR_MIN: f32 = -20.0;
const SNR_MAX: f32 = 10.0;
/// How long to remember packets seen on air.
const MEMORY: Duration = Duration::from_secs(600);

/// Firmware `computeSlotTimeMsec`: CAD (2 symbols + 0.5) plus
/// propagation, turnaround and MAC time.
pub fn slot_time(m: &ModemConfig) -> Duration {
    m.symbol_time().mul_f64(2.5) + Duration::from_micros(7_600)
}

/// Contention window exponent for a received SNR. High SNR (a close sender)
/// gives a large window, so distant nodes relay first. Clamped, unlike the
/// firmware's unclamped `map()`.
pub fn cw_for_snr(snr: f32) -> u32 {
    let t = ((snr - SNR_MIN) / (SNR_MAX - SNR_MIN)).clamp(0.0, 1.0);
    CW_MIN + (t * (CW_MAX - CW_MIN) as f32) as u32
}

/// Delay before rebroadcasting a packet heard at `snr` (non-router role).
pub fn relay_delay(slot: Duration, snr: f32, rng: &mut impl RngExt) -> Duration {
    let slots = 2 * CW_MAX + rng.random_range(0..(1u32 << cw_for_snr(snr)));
    slot * slots
}

/// Delay before sending a packet meshtasticd originated. The firmware sizes
/// the window by channel utilisation; we assume a quiet channel (CW_MIN).
pub fn originate_delay(slot: Duration, rng: &mut impl RngExt) -> Duration {
    slot * rng.random_range(0..(1u32 << CW_MIN))
}

type Key = (u32, u32); // (from, id)

fn is_fresh_original(p: &MeshPacket) -> bool {
    p.transport_mechanism != TRANSPORT_MULTICAST_UDP
        && p.hop_limit == p.hop_start
        && p.relay_node == p.from & 0xFF
}

#[derive(Debug)]
struct Seen {
    last: Instant,
    snr: f32,
    /// Times this packet was heard on air.
    heard: u32,
    /// A neighbour rebroadcast a packet we originated.
    acked: bool,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum AirAction {
    /// Pass to meshtasticd.
    Forward,
    /// meshtasticd would reject it (its own packet echoed back).
    OwnEcho,
}

#[derive(Debug, Clone, PartialEq)]
pub enum UdpAction {
    /// Transmit after `delay`; re-check with `still_wanted` first.
    Send {
        delay: Duration,
        ticket: Ticket,
    },
    Drop(&'static str),
}

/// Snapshot taken when a send is scheduled, checked again when it fires.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Ticket {
    key: Key,
    heard_at_schedule: u32,
    relay: bool,
}

#[derive(Debug, Default)]
pub struct Tracker {
    seen: HashMap<Key, Seen>,
    local_node: Option<u32>,
}

impl Tracker {
    pub fn new(local_node: Option<u32>) -> Self {
        Self {
            seen: HashMap::new(),
            local_node,
        }
    }

    pub fn local_node(&self) -> Option<u32> {
        self.local_node
    }

    /// A frame was received on air.
    pub fn on_air(&mut self, p: &MeshPacket, now: Instant) -> AirAction {
        let own = self.local_node == Some(p.from);
        let e = self.seen.entry((p.from, p.id)).or_insert(Seen {
            last: now,
            snr: p.rx_snr,
            heard: 0,
            acked: false,
        });
        e.last = now;
        e.heard += 1;
        if own {
            e.acked = true;
            AirAction::OwnEcho
        } else {
            AirAction::Forward
        }
    }

    /// meshtasticd emitted a packet on UDP.
    pub fn on_udp(
        &mut self,
        p: &MeshPacket,
        slot: Duration,
        now: Instant,
        rng: &mut impl RngExt,
    ) -> UdpAction {
        let key = (p.from, p.id);
        let relay = p.transport_mechanism == TRANSPORT_MULTICAST_UDP;
        // Learn meshtasticd's node number from a packet it clearly
        // originated. Not-relayed packets also include MQTT downlink traffic
        // from other nodes, so require a fresh hop count and meshtasticd's
        // own relay byte (Router::send stamps its last byte).
        if self.local_node.is_none() && is_fresh_original(p) {
            self.local_node = Some(p.from);
        }
        let e = self.seen.entry(key).or_insert(Seen {
            last: now,
            snr: 0.0,
            heard: 0,
            acked: false,
        });
        e.last = now;
        if e.acked {
            return UdpAction::Drop("neighbour already rebroadcast it (implicit ACK)");
        }
        let delay = if relay {
            relay_delay(slot, e.snr, rng)
        } else {
            originate_delay(slot, rng)
        };
        UdpAction::Send {
            delay,
            ticket: Ticket {
                key,
                heard_at_schedule: e.heard,
                relay,
            },
        }
    }

    /// Re-check a scheduled send just before transmitting.
    pub fn still_wanted(&self, t: &Ticket) -> Result<(), &'static str> {
        let Some(e) = self.seen.get(&t.key) else {
            return Ok(());
        };
        if e.acked {
            return Err("neighbour rebroadcast it while queued (implicit ACK)");
        }
        if t.relay && e.heard > t.heard_at_schedule {
            return Err("another node rebroadcast it first");
        }
        Ok(())
    }

    pub fn prune(&mut self, now: Instant) {
        self.seen.retain(|_, e| now.duration_since(e.last) < MEMORY);
    }
}

#[cfg(test)]
mod tests {
    use rand::rngs::StdRng;
    use rand::SeedableRng;

    use super::super::proto::PayloadVariant;
    use super::*;
    use crate::config::Config;

    fn longfast() -> ModemConfig {
        Config::parse(include_str!("../../mesh-proxy.toml.example"))
            .unwrap()
            .profile("meshtastic")
            .unwrap()
            .clone()
    }

    fn pkt(from: u32, id: u32, transport: i32, snr: f32) -> MeshPacket {
        MeshPacket {
            from,
            to: 0xffff_ffff,
            channel: 8,
            payload_variant: Some(PayloadVariant::Encrypted(vec![1, 2, 3])),
            id,
            rx_time: None,
            rx_snr: snr,
            hop_limit: 3,
            want_ack: false,
            rx_rssi: None,
            via_mqtt: false,
            hop_start: 3,
            next_hop: 0,
            relay_node: 0,
            transport_mechanism: transport,
        }
    }

    const LOCAL: u32 = 0xccdd_eeff;
    const OTHER: u32 = 0x1234_5678;

    #[test]
    fn slot_time_matches_firmware_for_longfast() {
        // 2.5 * 8.192 ms + 7.6 ms = 28.08 ms (firmware truncates to 28).
        let s = slot_time(&longfast()).as_secs_f64() * 1000.0;
        assert!((s - 28.08).abs() < 0.01, "{s}");
    }

    #[test]
    fn contention_window_follows_snr() {
        assert_eq!(cw_for_snr(-30.0), 3);
        assert_eq!(cw_for_snr(-20.0), 3);
        assert_eq!(cw_for_snr(-5.0), 5);
        assert_eq!(cw_for_snr(10.0), 8);
        assert_eq!(cw_for_snr(25.0), 8);
    }

    #[test]
    fn delays_stay_in_firmware_ranges() {
        let slot = slot_time(&longfast());
        let mut rng = StdRng::seed_from_u64(1);
        for _ in 0..1000 {
            let d = relay_delay(slot, 6.0, &mut rng);
            // 16 slots floor, plus up to 2^CW - 1 more.
            assert!(d >= slot * 16 && d < slot * (16 + (1 << cw_for_snr(6.0))));
            assert!(originate_delay(slot, &mut rng) < slot * 8);
        }
        // Weak signals relay sooner on average than strong ones.
        let avg = |snr: f32, rng: &mut StdRng| {
            (0..2000)
                .map(|_| relay_delay(slot, snr, rng).as_secs_f64())
                .sum::<f64>()
                / 2000.0
        };
        assert!(avg(-15.0, &mut rng) < avg(8.0, &mut rng));
    }

    #[test]
    fn relay_uses_snr_heard_on_air_and_cancels_if_someone_else_relays() {
        let slot = slot_time(&longfast());
        let mut rng = StdRng::seed_from_u64(2);
        let mut t = Tracker::new(Some(LOCAL));
        let now = Instant::now();
        assert_eq!(t.on_air(&pkt(OTHER, 7, 0, -18.0), now), AirAction::Forward);
        let UdpAction::Send { delay, ticket } = t.on_udp(
            &pkt(OTHER, 7, TRANSPORT_MULTICAST_UDP, 0.0),
            slot,
            now,
            &mut rng,
        ) else {
            panic!("expected send")
        };
        // SNR -18 -> CW 3: at most 16 + 7 slots.
        assert!(delay < slot * 24);
        assert_eq!(t.still_wanted(&ticket), Ok(()));
        // Another node's rebroadcast heard while we wait.
        t.on_air(&pkt(OTHER, 7, 0, -10.0), now);
        assert!(t.still_wanted(&ticket).is_err());
    }

    #[test]
    fn implicit_ack_suppresses_own_retransmissions() {
        let slot = slot_time(&longfast());
        let mut rng = StdRng::seed_from_u64(3);
        let mut t = Tracker::new(None);
        let now = Instant::now();
        // meshtasticd originates; we learn its node number from it.
        let mut own = pkt(LOCAL, 9, 0, 0.0);
        own.relay_node = LOCAL & 0xFF;
        let first = t.on_udp(&own, slot, now, &mut rng);
        assert!(matches!(first, UdpAction::Send { .. }));
        assert_eq!(t.local_node(), Some(LOCAL));
        // A neighbour rebroadcasts it: an echo meshtasticd would drop.
        assert_eq!(t.on_air(&pkt(LOCAL, 9, 0, 5.0), now), AirAction::OwnEcho);
        // meshtasticd's retransmission is now redundant.
        assert!(matches!(
            t.on_udp(&pkt(LOCAL, 9, 0, 0.0), slot, now, &mut rng),
            UdpAction::Drop(_)
        ));
    }

    #[test]
    fn mqtt_downlink_traffic_does_not_set_local_node() {
        let slot = slot_time(&longfast());
        let mut rng = StdRng::seed_from_u64(5);
        let mut t = Tracker::new(None);
        let now = Instant::now();
        // Seen on the Pi: another node's packet, hop 5/6, relayed by us (0x8b).
        let mut mqtt = pkt(0x0c0d_0e0f, 1, 0, 0.0);
        mqtt.hop_limit = 5;
        mqtt.hop_start = 6;
        mqtt.relay_node = 0x8b;
        assert!(matches!(
            t.on_udp(&mqtt, slot, now, &mut rng),
            UdpAction::Send { .. }
        ));
        assert_eq!(t.local_node(), None);
        // A fresh packet whose relay byte is the sender's own last byte.
        let mut own = pkt(0x5e6f_7a8b, 2, 0, 0.0);
        own.relay_node = 0x8b;
        t.on_udp(&own, slot, now, &mut rng);
        assert_eq!(t.local_node(), Some(0x5e6f_7a8b));
    }

    #[test]
    fn queued_originated_send_is_cancelled_by_ack() {
        let slot = slot_time(&longfast());
        let mut rng = StdRng::seed_from_u64(4);
        let mut t = Tracker::new(Some(LOCAL));
        let now = Instant::now();
        let UdpAction::Send { ticket, .. } = t.on_udp(&pkt(LOCAL, 11, 0, 0.0), slot, now, &mut rng)
        else {
            panic!()
        };
        t.on_air(&pkt(LOCAL, 11, 0, 5.0), now);
        assert!(t.still_wanted(&ticket).is_err());
    }

    #[test]
    fn prune_forgets_old_packets() {
        let mut t = Tracker::new(Some(LOCAL));
        let now = Instant::now();
        t.on_air(&pkt(OTHER, 1, 0, 0.0), now);
        t.prune(now + MEMORY + Duration::from_secs(1));
        assert!(t.seen.is_empty());
    }
}
