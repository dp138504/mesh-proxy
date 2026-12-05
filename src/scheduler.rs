//! CAD scan scheduler: owns the radio, alternates channel activity detection
//! across profiles, receives whatever it detects, and transmits queued frames
//! with listen-before-talk.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::Result;
use tokio::sync::{mpsc, oneshot};
use tracing::{debug, info, warn};

use crate::radio::{IrqFlags, ModemConfig, Radio};

/// Index into the scheduler's profile list.
pub type ProfileId = usize;

#[derive(Debug, Clone)]
pub struct Profile {
    pub name: String,
    pub modem: ModemConfig,
}

#[derive(Debug, Clone, PartialEq)]
pub struct RxFrame {
    pub profile: ProfileId,
    pub data: Vec<u8>,
    pub rssi_dbm: f32,
    pub snr_db: f32,
}

#[derive(Debug, Clone, PartialEq)]
pub enum TxOutcome {
    Sent {
        airtime: Duration,
    },
    /// Channel stayed busy through every listen-before-talk attempt.
    ChannelBusy,
    Failed(String),
}

#[derive(Debug)]
pub struct TxRequest {
    pub profile: ProfileId,
    pub data: Vec<u8>,
    pub done: Option<oneshot::Sender<TxOutcome>>,
}

#[derive(Debug, Default, Clone, PartialEq)]
pub struct ProfileStats {
    pub cads: u64,
    pub hits: u64,
    pub rx_ok: u64,
    pub crc_err: u64,
    pub hdr_err: u64,
    pub false_pos: u64,
    pub rx_stuck: u64,
    pub cad_errors: u64,
    pub tx_ok: u64,
    pub tx_deferred: u64,
    pub tx_dropped: u64,
}

#[derive(Debug, Clone)]
pub struct SchedulerOptions {
    /// Symbols to wait for a preamble lock after a CAD hit.
    pub rx_symbols: u32,
    /// Listen-before-talk attempts before giving up on a frame.
    pub max_tx_defers: u32,
    /// Sample the noise floor of one profile every this many passes (0 = never).
    pub noise_every_passes: u64,
    /// How long RSSI needs after entering RX before it reads true.
    pub rssi_settle: Duration,
}

impl Default for SchedulerOptions {
    fn default() -> Self {
        Self {
            rx_symbols: 8,
            max_tx_defers: 20,
            noise_every_passes: 64,
            rssi_settle: Duration::from_millis(12),
        }
    }
}

/// Per-profile RSSI readings, shared with the bridges.
#[derive(Debug)]
pub struct NoiseFloor {
    /// Tenths of a dBm; `UNKNOWN` until the first sample.
    floor: Vec<AtomicI32>,
    last: Vec<AtomicI32>,
}

const UNKNOWN: i32 = i32::MIN;

fn load(v: &AtomicI32) -> Option<f32> {
    match v.load(Ordering::Relaxed) {
        UNKNOWN => None,
        t => Some(t as f32 / 10.0),
    }
}

impl NoiseFloor {
    pub fn new(n: usize) -> Self {
        let unknown = || (0..n).map(|_| AtomicI32::new(UNKNOWN)).collect();
        Self {
            floor: unknown(),
            last: unknown(),
        }
    }

    pub fn floor_dbm(&self, p: ProfileId) -> Option<f32> {
        self.floor.get(p).and_then(load)
    }

    pub fn last_dbm(&self, p: ProfileId) -> Option<f32> {
        self.last.get(p).and_then(load)
    }

    fn record(&self, p: ProfileId, sample: f32) {
        let floor = update_floor(self.floor_dbm(p), sample);
        self.last[p].store((sample * 10.0).round() as i32, Ordering::Relaxed);
        self.floor[p].store((floor * 10.0).round() as i32, Ordering::Relaxed);
    }
}

/// Slow average of RSSI samples, ignoring ones well above the floor (those
/// are most likely a packet in progress).
fn update_floor(floor: Option<f32>, sample: f32) -> f32 {
    match floor {
        None => sample,
        Some(f) if sample > f + 10.0 => f,
        Some(f) => f + (sample - f) / 8.0,
    }
}

struct Pending {
    req: TxRequest,
    defers: u32,
}

pub struct Scheduler<R: Radio> {
    radio: R,
    profiles: Vec<Profile>,
    opts: SchedulerOptions,
    rx_out: mpsc::UnboundedSender<RxFrame>,
    tx_in: mpsc::UnboundedReceiver<TxRequest>,
    queue: VecDeque<Pending>,
    stats: Vec<ProfileStats>,
    passes: u64,
    noise: Arc<NoiseFloor>,
}

/// Handles the rest of the program uses to talk to a running scheduler.
pub struct SchedulerHandles {
    pub rx: mpsc::UnboundedReceiver<RxFrame>,
    pub tx: mpsc::UnboundedSender<TxRequest>,
    pub noise: Arc<NoiseFloor>,
}

enum Heard {
    Frame,
    Nothing,
}

impl<R: Radio> Scheduler<R> {
    pub fn new(
        radio: R,
        profiles: Vec<Profile>,
        opts: SchedulerOptions,
    ) -> (Self, SchedulerHandles) {
        let (rx_out, rx) = mpsc::unbounded_channel();
        let (tx, tx_in) = mpsc::unbounded_channel();
        let n = profiles.len();
        let noise = Arc::new(NoiseFloor::new(n));
        let s = Self {
            radio,
            profiles,
            opts,
            rx_out,
            tx_in,
            queue: VecDeque::new(),
            stats: vec![ProfileStats::default(); n],
            passes: 0,
            noise: noise.clone(),
        };
        (s, SchedulerHandles { rx, tx, noise })
    }

    #[cfg(test)]
    pub fn stats(&self) -> &[ProfileStats] {
        &self.stats
    }

    #[cfg(test)]
    pub fn radio(&self) -> &R {
        &self.radio
    }

    /// Run until `shutdown` is set, logging stats every `stats_every`.
    pub fn run(mut self, shutdown: Arc<AtomicBool>, stats_every: Duration) -> Result<()> {
        let mut last = Instant::now();
        let mut last_passes = 0;
        while !shutdown.load(Ordering::Relaxed) {
            self.step()?;
            if last.elapsed() >= stats_every {
                let passes = self.passes - last_passes;
                let pass_ms = last.elapsed().as_secs_f64() * 1000.0 / passes.max(1) as f64;
                info!(passes, pass_ms = format!("{pass_ms:.1}"), "scheduler");
                for (i, (p, s)) in self.profiles.iter().zip(&self.stats).enumerate() {
                    let noise = self.noise.floor_dbm(i);
                    info!(profile = p.name, ?noise, ?s, "profile stats");
                }
                last = Instant::now();
                last_passes = self.passes;
            }
        }
        self.radio.standby()
    }

    /// One pass: at most one transmission, then one CAD per profile.
    pub fn step(&mut self) -> Result<()> {
        while let Ok(req) = self.tx_in.try_recv() {
            if req.profile >= self.profiles.len() {
                reply(
                    req.done,
                    TxOutcome::Failed(format!("no profile {}", req.profile)),
                );
                continue;
            }
            self.queue.push_back(Pending { req, defers: 0 });
        }
        self.try_transmit()?;
        for p in 0..self.profiles.len() {
            self.scan(p)?;
        }
        let every = self.opts.noise_every_passes;
        if every > 0 && self.passes % every == every - 1 {
            let p = (self.passes / every) as usize % self.profiles.len();
            self.sample_noise(p)?;
        }
        self.passes += 1;
        Ok(())
    }

    fn cad_timeout(&self, p: ProfileId) -> Duration {
        let m = &self.profiles[p].modem;
        m.symbol_time() * (u32::from(m.cad_params().symbols) * 4) + Duration::from_millis(20)
    }

    /// Run one CAD; returns whether activity was detected (None on error).
    fn cad(&mut self, p: ProfileId) -> Result<Option<bool>> {
        let modem = self.profiles[p].modem.clone();
        self.radio.configure(&modem)?;
        self.radio.start_cad(modem.cad_params())?;
        self.stats[p].cads += 1;
        let irq = self
            .radio
            .wait_irq(self.cad_timeout(p))?
            .unwrap_or_default();
        if !irq.has(IrqFlags::CAD_DONE) {
            self.stats[p].cad_errors += 1;
            warn!(
                profile = self.profiles[p].name,
                irq = format!("{:#06x}", irq.0),
                "CAD did not complete"
            );
            self.radio.standby()?;
            return Ok(None);
        }
        Ok(Some(irq.has(IrqFlags::CAD_DETECTED)))
    }

    fn scan(&mut self, p: ProfileId) -> Result<()> {
        if self.cad(p)? == Some(true) {
            self.receive(p)?;
        }
        Ok(())
    }

    /// Called right after a CAD hit, with the radio still tuned to `p`.
    fn receive(&mut self, p: ProfileId) -> Result<Heard> {
        self.stats[p].hits += 1;
        let modem = &self.profiles[p].modem;
        let rx_timeout = modem.symbol_time() * self.opts.rx_symbols;
        let deadline = modem.airtime(255) + Duration::from_millis(100);
        self.radio.start_rx(Some(rx_timeout))?;
        let heard = match self.radio.wait_irq(deadline)? {
            Some(irq) if irq.has(IrqFlags::RX_DONE) => {
                let pkt = self.radio.read_packet(irq)?;
                if pkt.crc_ok {
                    self.stats[p].rx_ok += 1;
                    debug!(profile = self.profiles[p].name, len = pkt.data.len(), "rx");
                    // A closed receiver just means nobody is listening.
                    let _ = self.rx_out.send(RxFrame {
                        profile: p,
                        data: pkt.data,
                        rssi_dbm: pkt.rssi_dbm,
                        snr_db: pkt.snr_db,
                    });
                    Heard::Frame
                } else {
                    self.stats[p].crc_err += 1;
                    Heard::Frame
                }
            }
            Some(irq) if irq.has(IrqFlags::HEADER_ERR) => {
                self.stats[p].hdr_err += 1;
                Heard::Frame
            }
            Some(irq) if irq.has(IrqFlags::TIMEOUT) => {
                self.stats[p].false_pos += 1;
                Heard::Nothing
            }
            other => {
                self.stats[p].rx_stuck += 1;
                warn!(
                    profile = self.profiles[p].name,
                    ?other,
                    "RX ended without a result"
                );
                Heard::Nothing
            }
        };
        self.radio.standby()?;
        Ok(heard)
    }

    fn sample_noise(&mut self, p: ProfileId) -> Result<()> {
        let modem = self.profiles[p].modem.clone();
        self.radio.configure(&modem)?;
        self.radio.start_rx(None)?;
        self.radio.delay(self.opts.rssi_settle);
        let rssi = self.radio.rssi_now();
        self.radio.standby()?;
        self.noise.record(p, rssi?);
        Ok(())
    }

    fn try_transmit(&mut self) -> Result<()> {
        let Some(mut pending) = self.queue.pop_front() else {
            return Ok(());
        };
        let p = pending.req.profile;
        // Listen before talk: if the channel is busy, receive instead and
        // retry next pass.
        match self.cad(p)? {
            Some(true) => {
                self.stats[p].tx_deferred += 1;
                self.receive(p)?;
                pending.defers += 1;
                if pending.defers > self.opts.max_tx_defers {
                    self.stats[p].tx_dropped += 1;
                    reply(pending.req.done, TxOutcome::ChannelBusy);
                } else {
                    self.queue.push_front(pending);
                }
                return Ok(());
            }
            None => {
                self.queue.push_front(pending);
                return Ok(());
            }
            Some(false) => {}
        }
        let airtime = self.profiles[p].modem.airtime(pending.req.data.len());
        let outcome = match self.radio.start_tx(&pending.req.data) {
            Err(e) => TxOutcome::Failed(e.to_string()),
            Ok(()) => match self
                .radio
                .wait_irq(airtime * 2 + Duration::from_millis(100))?
            {
                Some(irq) if irq.has(IrqFlags::TX_DONE) => {
                    self.stats[p].tx_ok += 1;
                    TxOutcome::Sent { airtime }
                }
                other => TxOutcome::Failed(format!("no TX_DONE: {other:?}")),
            },
        };
        self.radio.standby()?;
        reply(pending.req.done, outcome);
        Ok(())
    }
}

fn reply(done: Option<oneshot::Sender<TxOutcome>>, outcome: TxOutcome) {
    if let Some(tx) = done {
        let _ = tx.send(outcome);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;
    use crate::radio::fake::{AirPacket, FakeRadio};

    fn profiles() -> Vec<Profile> {
        let cfg = Config::parse(include_str!("../mesh-proxy.toml.example")).unwrap();
        ["meshtastic", "meshcore"]
            .iter()
            .map(|n| Profile {
                name: n.to_string(),
                modem: cfg.profile(n).unwrap().clone(),
            })
            .collect()
    }

    const MT: ProfileId = 0;
    const MC: ProfileId = 1;

    fn air(p: ProfileId, start_ms: u64, len: usize, tag: u8) -> AirPacket {
        AirPacket {
            modem: profiles()[p].modem.clone(),
            start: Duration::from_millis(start_ms),
            data: vec![tag; len],
        }
    }

    fn run_until(s: &mut Scheduler<FakeRadio>, ms: u64) {
        while s.radio().now < Duration::from_millis(ms) {
            s.step().unwrap();
        }
    }

    fn drain(h: &mut SchedulerHandles) -> Vec<RxFrame> {
        std::iter::from_fn(|| h.rx.try_recv().ok()).collect()
    }

    #[test]
    fn pass_time_is_short_enough_to_catch_both_preambles() {
        let (mut s, _h) = Scheduler::new(FakeRadio::new(vec![]), profiles(), Default::default());
        run_until(&mut s, 3000);
        let pass = s.radio().now / s.passes as u32;
        let mc_preamble = profiles()[MC].modem.preamble_time();
        assert!(
            pass * 2 < mc_preamble,
            "pass {pass:?} vs MeshCore preamble {mc_preamble:?}"
        );
    }

    #[test]
    fn receives_on_both_profiles_tagged_correctly() {
        let pkts = vec![
            air(MT, 100, 30, 0xAA),
            air(MC, 1500, 40, 0xBB),
            air(MT, 2500, 60, 0xCC),
        ];
        let (mut s, mut h) = Scheduler::new(FakeRadio::new(pkts), profiles(), Default::default());
        run_until(&mut s, 5000);
        let got: Vec<_> = drain(&mut h)
            .into_iter()
            .map(|f| (f.profile, f.data[0]))
            .collect();
        assert_eq!(got, vec![(MT, 0xAA), (MC, 0xBB), (MT, 0xCC)]);
        assert_eq!(s.stats()[MT].rx_ok, 2);
        assert_eq!(s.stats()[MC].rx_ok, 1);
    }

    #[test]
    fn every_meshcore_start_offset_is_caught() {
        // Sweep the packet start across a whole scan cycle in 1 ms steps.
        for offset in 0..40 {
            let pkts = vec![air(MC, 200 + offset, 20, 0x11)];
            let (mut s, mut h) =
                Scheduler::new(FakeRadio::new(pkts), profiles(), Default::default());
            run_until(&mut s, 800);
            assert_eq!(
                drain(&mut h).len(),
                1,
                "missed MeshCore packet at offset {offset} ms"
            );
        }
    }

    #[test]
    fn overlapping_packet_on_other_profile_is_lost() {
        // A long LongFast frame occupies the radio; MeshCore traffic that
        // starts and finishes meanwhile cannot be heard. Documents the cost.
        let pkts = vec![air(MT, 100, 200, 0xAA), air(MC, 400, 10, 0xBB)];
        let (mut s, mut h) = Scheduler::new(FakeRadio::new(pkts), profiles(), Default::default());
        run_until(&mut s, 3000);
        let got: Vec<_> = drain(&mut h).into_iter().map(|f| f.profile).collect();
        assert_eq!(got, vec![MT]);
    }

    #[test]
    fn transmits_on_requested_profile_and_replies() {
        let (mut s, h) = Scheduler::new(FakeRadio::new(vec![]), profiles(), Default::default());
        let (done, rx) = oneshot::channel();
        h.tx.send(TxRequest {
            profile: MC,
            data: vec![1, 2, 3, 4],
            done: Some(done),
        })
        .unwrap();
        s.step().unwrap();
        let sent = &s.radio().transmitted;
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0].modem.frequency_hz, 910_525_000);
        assert_eq!(sent[0].data, vec![1, 2, 3, 4]);
        match rx.blocking_recv().unwrap() {
            TxOutcome::Sent { airtime } => assert!(airtime > Duration::from_millis(100)),
            other => panic!("{other:?}"),
        }
        assert_eq!(s.stats()[MC].tx_ok, 1);
    }

    #[test]
    fn listen_before_talk_receives_first_then_transmits() {
        // Channel busy with an incoming MeshCore frame when we want to send.
        let pkts = vec![air(MC, 0, 50, 0xBB)];
        let (mut s, mut h) = Scheduler::new(FakeRadio::new(pkts), profiles(), Default::default());
        h.tx.send(TxRequest {
            profile: MC,
            data: vec![9; 8],
            done: None,
        })
        .unwrap();
        run_until(&mut s, 1000);
        assert_eq!(drain(&mut h).len(), 1, "incoming frame received");
        let sent = &s.radio().transmitted;
        assert_eq!(sent.len(), 1);
        let incoming_end = profiles()[MC].modem.airtime(50);
        assert!(
            sent[0].start >= incoming_end,
            "transmitted over the incoming frame"
        );
        assert_eq!(s.stats()[MC].tx_deferred, 1);
    }

    #[test]
    fn rejects_unknown_profile() {
        let (mut s, h) = Scheduler::new(FakeRadio::new(vec![]), profiles(), Default::default());
        let (done, rx) = oneshot::channel();
        h.tx.send(TxRequest {
            profile: 7,
            data: vec![1],
            done: Some(done),
        })
        .unwrap();
        s.step().unwrap();
        assert!(matches!(rx.blocking_recv().unwrap(), TxOutcome::Failed(_)));
        assert!(s.radio().transmitted.is_empty());
    }

    #[test]
    fn floor_ignores_spikes_and_averages_slowly() {
        assert_eq!(update_floor(None, -110.0), -110.0);
        assert_eq!(update_floor(Some(-110.0), -90.0), -110.0, "packet ignored");
        assert_eq!(update_floor(Some(-110.0), -102.0), -109.0);
        assert_eq!(update_floor(Some(-110.0), -118.0), -111.0);
    }

    #[test]
    fn samples_noise_round_robin() {
        let opts = SchedulerOptions {
            noise_every_passes: 4,
            ..Default::default()
        };
        let (mut s, h) = Scheduler::new(FakeRadio::new(vec![]), profiles(), opts);
        for _ in 0..4 {
            s.step().unwrap();
        }
        assert_eq!(h.noise.floor_dbm(MT), Some(-110.0));
        assert_eq!(h.noise.floor_dbm(MC), None);
        for _ in 0..4 {
            s.step().unwrap();
        }
        assert_eq!(h.noise.last_dbm(MC), Some(-110.0));
        assert_eq!(h.noise.floor_dbm(99), None);
    }
}
