mod config;
mod meshcore;
mod meshtastic;
mod notify;
mod radio;
mod scheduler;

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::Result;
use clap::{Parser, Subcommand};
use tracing::{info, warn};

use config::Config;
use radio::hal::PiHal;
use radio::sx126x::Sx126x;
use radio::{Bandwidth, IrqFlags, ModemConfig, Radio};
use scheduler::{Profile, ProfileId, Scheduler, SchedulerHandles, SchedulerOptions};

#[derive(Parser)]
#[command(version, about = "Share one SX1262 between meshtasticd and MeshCore")]
struct Cli {
    #[arg(short, long, default_value = "/etc/mesh-proxy/mesh-proxy.toml")]
    config: PathBuf,
    /// Override radio.tcxo_delay_us from the config.
    #[arg(long, global = true)]
    tcxo_delay_us: Option<u32>,
    #[command(subcommand)]
    cmd: Cmd,
}

/// Pick a profile from the config, optionally overriding its settings.
#[derive(clap::Args)]
struct ProfileArgs {
    #[arg(short, long, default_value = "meshtastic")]
    profile: String,
    #[arg(long)]
    freq_mhz: Option<f64>,
    #[arg(long)]
    bw_khz: Option<f64>,
    #[arg(long)]
    sf: Option<u8>,
    /// Coding rate denominator (5..=8).
    #[arg(long)]
    cr: Option<u8>,
    /// Sync word, e.g. 0x12.
    #[arg(long, value_parser = parse_u8)]
    sync_word: Option<u8>,
    #[arg(long)]
    cad_symbols: Option<u8>,
    #[arg(long)]
    det_peak: Option<u8>,
    #[arg(long)]
    det_min: Option<u8>,
}

/// Map kHz (e.g. 62.5, 7.8) to the nearest bandwidth the SX126x supports.
fn nearest_bandwidth(khz: f64) -> Result<Bandwidth> {
    let hz = (khz * 1000.0).round() as u32;
    let best = Bandwidth::SUPPORTED
        .into_iter()
        .min_by_key(|s| s.abs_diff(hz))
        .expect("non-empty");
    Bandwidth::new(best)
}

fn parse_u8(s: &str) -> Result<u8, String> {
    let r = match s.strip_prefix("0x") {
        Some(h) => u8::from_str_radix(h, 16),
        None => s.parse(),
    };
    r.map_err(|e| e.to_string())
}

impl ProfileArgs {
    fn resolve(&self, cfg: &Config) -> Result<ModemConfig> {
        let mut m = cfg.profile(&self.profile)?.clone();
        if let Some(f) = self.freq_mhz {
            m.frequency_hz = (f * 1e6).round() as u32;
        }
        if let Some(bw) = self.bw_khz {
            // 62.5 -> 62500, 7.8 -> 7810 etc.
            m.bandwidth_hz = nearest_bandwidth(bw)?;
        }
        m.spreading_factor = self.sf.unwrap_or(m.spreading_factor);
        m.coding_rate = self.cr.unwrap_or(m.coding_rate);
        m.sync_word = self.sync_word.unwrap_or(m.sync_word);
        m.cad.symbols = self.cad_symbols.or(m.cad.symbols);
        m.cad.det_peak = self.det_peak.or(m.cad.det_peak);
        m.cad.det_min = self.det_min.or(m.cad.det_min);
        m.validate()?;
        Ok(m)
    }
}

#[derive(Subcommand)]
enum Cmd {
    /// Validate the config file and exit, without touching the radio.
    Check,
    /// Reset the radio and print chip status, to check wiring.
    Probe,
    /// Receive continuously on one profile and print every frame.
    Listen(ProfileArgs),
    /// Run back-to-back CAD on one profile; on detection, try to receive the
    /// frame. Prints hit/packet counts every 10 s.
    Cad {
        #[command(flatten)]
        profile: ProfileArgs,
        /// Symbols to wait for a preamble lock after a CAD hit.
        #[arg(long, default_value_t = 8)]
        rx_symbols: u32,
        /// Print what every CAD hit turned into.
        #[arg(long)]
        verbose_hits: bool,
    },
    /// Transmit one frame (hex) and wait for TX_DONE. This keys the
    /// transmitter on a real mesh channel; use sparingly.
    Tx {
        #[command(flatten)]
        profile: ProfileArgs,
        hex: String,
    },
    /// Peak-hold RSSI on the profile's frequency, or across a sweep, to find
    /// where a transmitter actually is.
    Rssi {
        #[command(flatten)]
        profile: ProfileArgs,
        /// Sweep "START,STOP,STEP" in MHz, e.g. 902,928,0.125.
        #[arg(long)]
        sweep: Option<String>,
        #[arg(long, default_value_t = 60)]
        secs: u64,
        /// Settle time after retuning before reading RSSI (sweep only).
        #[arg(long, default_value_t = 12000)]
        settle_us: u64,
    },
    /// Run the proxy: radio scheduler plus the configured daemon bridges.
    Serve {
        /// Log what would be transmitted instead of transmitting.
        #[arg(long)]
        no_tx: bool,
        /// Seconds between scheduler stats log lines.
        #[arg(long, default_value_t = 300)]
        stats_secs: u64,
    },
    /// Run the CAD scheduler over several profiles and print every frame.
    Run {
        /// Profiles to scan, in order (default: all in the config).
        #[arg(long, value_delimiter = ',')]
        profiles: Vec<String>,
        /// Stop after this many seconds.
        #[arg(long)]
        secs: Option<u64>,
        /// Seconds between stats log lines.
        #[arg(long, default_value_t = 30)]
        stats_secs: u64,
        /// Symbols to wait for a preamble lock after a CAD hit.
        #[arg(long, default_value_t = 8)]
        rx_symbols: u32,
    },
    /// Continuous RX that polls the IRQ register and reports every event,
    /// including preamble/sync/header detection, optionally hopping through
    /// frequency offsets to find a transmitter that is off-frequency.
    Irqdiag {
        #[command(flatten)]
        profile: ProfileArgs,
        /// Offsets in kHz to cycle through, e.g. -20,-10,0,10,20.
        #[arg(long, value_delimiter = ',', allow_negative_numbers = true)]
        hop_khz: Vec<f64>,
        /// Spreading factors to cycle through, e.g. 7,8,9,10,11,12.
        #[arg(long, value_delimiter = ',')]
        sf_list: Vec<u8>,
        /// Bandwidths in kHz to cycle through, e.g. 62.5,125,250.
        #[arg(long, value_delimiter = ',')]
        bw_list: Vec<f64>,
        /// Seconds per (offset, SF, BW) slot.
        #[arg(long, default_value_t = 4)]
        dwell: u64,
        #[arg(long, default_value_t = 90)]
        secs: u64,
    },
}

fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()),
        )
        .init();
    let cli = Cli::parse();
    let mut cfg = Config::load(&cli.config)?;
    if let Some(d) = cli.tcxo_delay_us {
        cfg.radio.tcxo_delay_us = d;
    }
    if let Cmd::Check = cli.cmd {
        return check(&cfg);
    }
    let mut dev = Sx126x::new(PiHal::open(&cfg.radio)?, &cfg.radio)?;

    match cli.cmd {
        Cmd::Check => unreachable!("handled before opening the radio"),
        Cmd::Probe => {
            let p = dev.probe()?;
            let mode = (p.status >> 4) & 0x7;
            info!(
                status = format!("{:#04x}", p.status),
                chip_mode = mode,
                sync_word_reg = format!("{:02x}{:02x}", p.sync_word_reg[0], p.sync_word_reg[1]),
                device_errors = format!("{:#06x}", p.device_errors),
                "probe"
            );
            // After reset the LoRa sync word register holds 0x1424 (private network).
            if p.sync_word_reg == [0x14, 0x24] && mode == 2 {
                println!("OK: SX126x responding, in STDBY_RC");
            } else {
                println!("UNEXPECTED: check wiring/pins (expected sync 1424, chip mode 2)");
            }
        }
        Cmd::Listen(p) => listen(&mut dev, &p.resolve(&cfg)?, &p.profile)?,
        Cmd::Cad {
            profile: p,
            rx_symbols,
            verbose_hits,
        } => cad(
            &mut dev,
            &p.resolve(&cfg)?,
            &p.profile,
            rx_symbols,
            verbose_hits,
        )?,
        Cmd::Tx { profile: p, hex } => tx(&mut dev, &p.resolve(&cfg)?, &hex)?,
        Cmd::Rssi {
            profile: p,
            sweep,
            settle_us,
            secs,
        } => rssi(
            &mut dev,
            &p.resolve(&cfg)?,
            sweep.as_deref(),
            secs,
            settle_us,
        )?,
        Cmd::Serve { no_tx, stats_secs } => serve(dev, &cfg, no_tx, stats_secs)?,
        Cmd::Run {
            profiles,
            secs,
            stats_secs,
            rx_symbols,
        } => run(dev, &cfg, &profiles, secs, stats_secs, rx_symbols)?,
        Cmd::Irqdiag {
            profile: p,
            hop_khz,
            sf_list,
            bw_list,
            dwell,
            secs,
        } => irqdiag(
            &mut dev,
            &p.resolve(&cfg)?,
            &hop_khz,
            &sf_list,
            &bw_list,
            dwell,
            secs,
        )?,
    }
    Ok(())
}

fn cad(
    dev: &mut impl Radio,
    modem: &ModemConfig,
    profile: &str,
    rx_symbols: u32,
    verbose_hits: bool,
) -> Result<()> {
    dev.configure(modem)?;
    let params = modem.cad_params();
    // The RX timer stops once a preamble locks, so this only bounds how long
    // a CAD false positive keeps us listening.
    let rx_timeout = modem.symbol_time() * rx_symbols;
    let rx_deadline = modem.symbol_time() * 600; // > longest frame
    info!(
        profile,
        freq_hz = modem.frequency_hz,
        bw = modem.bandwidth_hz.hz(),
        sf = modem.spreading_factor,
        ?params,
        ?rx_timeout,
        "CAD loop (Ctrl-C to stop)"
    );
    #[derive(Default)]
    struct Stats {
        cads: u64,
        hits: u64,
        pkts: u64,
        crc_err: u64,
        hdr_err: u64,
        timeouts: u64,
        timeout_after_preamble: u64,
        cad_time: Duration,
        rx_time: Duration,
    }
    let mut s = Stats::default();
    let mut last = Instant::now();
    loop {
        let t0 = Instant::now();
        dev.start_cad(params)?;
        let irq = dev
            .wait_irq(Duration::from_millis(500))?
            .unwrap_or_default();
        s.cad_time += t0.elapsed();
        s.cads += 1;
        if !irq.has(IrqFlags::CAD_DONE) {
            warn!(irq = format!("{:#06x}", irq.0), "CAD did not complete");
        } else if irq.has(IrqFlags::CAD_DETECTED) {
            s.hits += 1;
            let t1 = Instant::now();
            dev.start_rx(Some(rx_timeout))?;
            let result = dev.wait_irq(rx_deadline)?;
            if verbose_hits {
                println!(
                    "hit -> {} after {:?}",
                    result.map_or("nothing".into(), irq_names),
                    t1.elapsed()
                );
            }
            match result {
                Some(rx) if rx.has(IrqFlags::RX_DONE) => {
                    let pkt = dev.read_packet(rx)?;
                    if pkt.crc_ok {
                        s.pkts += 1;
                    } else {
                        s.crc_err += 1;
                    }
                    println!(
                        "{profile} len={:3} rssi={:6.1} snr={:5.1} crc={} {}",
                        pkt.data.len(),
                        pkt.rssi_dbm,
                        pkt.snr_db,
                        if pkt.crc_ok { "ok " } else { "BAD" },
                        hex(&pkt.data)
                    );
                }
                Some(rx) if rx.has(IrqFlags::HEADER_ERR) => s.hdr_err += 1,
                Some(rx) if rx.has(IrqFlags::TIMEOUT) => {
                    s.timeouts += 1;
                    if rx.has(IrqFlags::PREAMBLE_DETECTED) {
                        s.timeout_after_preamble += 1;
                    }
                }
                other => warn!(?other, "RX ended without a result"),
            }
            dev.standby()?;
            s.rx_time += t1.elapsed();
        }
        if last.elapsed() >= Duration::from_secs(10) {
            info!(
                cads = s.cads,
                hits = s.hits,
                pkts = s.pkts,
                crc_err = s.crc_err,
                hdr_err = s.hdr_err,
                false_pos = s.timeouts,
                timeout_after_preamble = s.timeout_after_preamble,
                avg_cad_us = (s.cad_time.as_micros() / u128::from(s.cads.max(1))) as u64,
                rx_ms = s.rx_time.as_millis() as u64,
                "CAD stats"
            );
            s = Stats::default();
            last = Instant::now();
        }
    }
}

fn tx(dev: &mut impl Radio, modem: &ModemConfig, hex: &str) -> Result<()> {
    let data = unhex(hex)?;
    dev.configure(modem)?;
    let t0 = Instant::now();
    dev.start_tx(&data)?;
    match dev.wait_irq(Duration::from_secs(5))? {
        Some(irq) if irq.has(IrqFlags::TX_DONE) => {
            println!("TX_DONE after {:?} ({} bytes)", t0.elapsed(), data.len())
        }
        other => println!("TX did not complete: {other:?}"),
    }
    dev.standby()
}

fn unhex(s: &str) -> Result<Vec<u8>> {
    anyhow::ensure!(
        s.len().is_multiple_of(2),
        "hex string must have even length"
    );
    (0..s.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&s[i..i + 2], 16).map_err(Into::into))
        .collect()
}

fn listen(dev: &mut impl Radio, modem: &ModemConfig, profile: &str) -> Result<()> {
    dev.configure(modem)?;
    dev.start_rx(None)?;
    info!(
        profile,
        freq_hz = modem.frequency_hz,
        bw = modem.bandwidth_hz.hz(),
        sf = modem.spreading_factor,
        cr = modem.coding_rate,
        sync = format!("{:#04x}", modem.sync_word),
        "listening (Ctrl-C to stop)"
    );
    loop {
        let Some(irq) = dev.wait_irq(Duration::from_secs(10))? else {
            info!(rssi_dbm = dev.rssi_now()?, "no traffic in 10 s");
            continue;
        };
        if irq.has(IrqFlags::RX_DONE) {
            let pkt = dev.read_packet(irq)?;
            println!(
                "{} len={:3} rssi={:6.1} snr={:5.1} crc={} {}",
                profile,
                pkt.data.len(),
                pkt.rssi_dbm,
                pkt.snr_db,
                if pkt.crc_ok { "ok " } else { "BAD" },
                hex(&pkt.data)
            );
        } else if irq.has(IrqFlags::HEADER_ERR) {
            warn!("header error");
        } else {
            info!(irq = format!("{:#06x}", irq.0), "irq");
        }
    }
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

fn rssi(
    dev: &mut impl Radio,
    modem: &ModemConfig,
    sweep: Option<&str>,
    secs: u64,
    settle_us: u64,
) -> Result<()> {
    let freqs: Vec<u32> = match sweep {
        None => vec![modem.frequency_hz],
        Some(s) => {
            let v: Vec<f64> = s
                .split(',')
                .map(|x| x.trim().parse::<f64>())
                .collect::<Result<_, _>>()?;
            anyhow::ensure!(
                v.len() == 3 && v[2] > 0.0,
                "sweep must be START,STOP,STEP in MHz"
            );
            let n = ((v[1] - v[0]) / v[2]).floor() as u32 + 1;
            (0..n)
                .map(|i| ((v[0] + f64::from(i) * v[2]) * 1e6).round() as u32)
                .collect()
        }
    };
    let mut peak = vec![f32::MIN; freqs.len()];
    let mut sum = vec![0f64; freqs.len()];
    let mut n = vec![0u64; freqs.len()];
    let end = Instant::now() + Duration::from_secs(secs);
    let mut last_report = Instant::now();
    info!(points = freqs.len(), secs, "RSSI peak-hold (transmit now)");
    let mut m = modem.clone();
    let single = freqs.len() == 1;
    if single {
        dev.configure(&m)?;
        dev.start_rx(None)?;
    }
    let mut sec_peak = f32::MIN;
    while Instant::now() < end {
        for (i, &f) in freqs.iter().enumerate() {
            if !single {
                m.frequency_hz = f;
                dev.configure(&m)?;
                dev.start_rx(None)?;
                std::thread::sleep(Duration::from_micros(settle_us));
            } else {
                std::thread::sleep(Duration::from_micros(500));
            }
            let r = dev.rssi_now()?;
            sum[i] += f64::from(r);
            n[i] += 1;
            sec_peak = sec_peak.max(r);
            if r > peak[i] {
                peak[i] = r;
            }
        }
        if last_report.elapsed() >= Duration::from_secs(1) {
            if single {
                println!(
                    "{:.3} MHz  peak(1s)={:6.1}  floor={:6.1}",
                    f64::from(freqs[0]) / 1e6,
                    sec_peak,
                    sum[0] / n[0] as f64
                );
            } else {
                let (i, p) = peak
                    .iter()
                    .enumerate()
                    .max_by(|a, b| a.1.total_cmp(b.1))
                    .expect("non-empty");
                println!(
                    "sweep: peak so far {:6.1} dBm at {:.3} MHz",
                    p,
                    f64::from(freqs[i]) / 1e6
                );
            }
            sec_peak = f32::MIN;
            last_report = Instant::now();
        }
    }
    dev.standby()?;
    let mut idx: Vec<usize> = (0..freqs.len()).collect();
    idx.sort_by(|&a, &b| {
        (peak[b] - (sum[b] / n[b] as f64) as f32)
            .total_cmp(&(peak[a] - (sum[a] / n[a] as f64) as f32))
    });
    println!("\nTop frequencies by peak above floor:");
    for &i in idx.iter().take(10) {
        let floor = sum[i] / n[i] as f64;
        println!(
            "  {:.3} MHz  peak={:6.1} dBm  floor={:6.1} dBm  (+{:.1} dB)",
            f64::from(freqs[i]) / 1e6,
            peak[i],
            floor,
            f64::from(peak[i]) - floor
        );
    }
    Ok(())
}

fn irq_names(f: IrqFlags) -> String {
    const NAMES: [(u16, &str); 10] = [
        (IrqFlags::TX_DONE, "TX_DONE"),
        (IrqFlags::RX_DONE, "RX_DONE"),
        (IrqFlags::PREAMBLE_DETECTED, "PREAMBLE"),
        (IrqFlags::SYNC_WORD_VALID, "SYNC_VALID"),
        (IrqFlags::HEADER_VALID, "HEADER_VALID"),
        (IrqFlags::HEADER_ERR, "HEADER_ERR"),
        (IrqFlags::CRC_ERR, "CRC_ERR"),
        (IrqFlags::CAD_DONE, "CAD_DONE"),
        (IrqFlags::CAD_DETECTED, "CAD_DETECTED"),
        (IrqFlags::TIMEOUT, "TIMEOUT"),
    ];
    NAMES
        .iter()
        .filter(|(b, _)| f.has(*b))
        .map(|(_, n)| *n)
        .collect::<Vec<_>>()
        .join("|")
}

fn irqdiag(
    dev: &mut impl Radio,
    modem: &ModemConfig,
    hop_khz: &[f64],
    sfs: &[u8],
    bws_khz: &[f64],
    dwell: u64,
    secs: u64,
) -> Result<()> {
    let or = |v: Vec<f64>, d: f64| if v.is_empty() { vec![d] } else { v };
    let offsets = or(hop_khz.to_vec(), 0.0);
    let bws = or(
        bws_khz.to_vec(),
        f64::from(modem.bandwidth_hz.hz()) / 1000.0,
    );
    let sfs = if sfs.is_empty() {
        vec![modem.spreading_factor]
    } else {
        sfs.to_vec()
    };
    // Every (offset, sf, bw) combination becomes one dwell slot.
    let mut variants = Vec::new();
    for &off in &offsets {
        for &bw in &bws {
            for &sf in &sfs {
                let mut m = modem.clone();
                m.frequency_hz = (f64::from(modem.frequency_hz) + off * 1000.0).round() as u32;
                m.bandwidth_hz = nearest_bandwidth(bw)?;
                m.spreading_factor = sf;
                m.validate()?;
                let label = format!("off={off:+.1}kHz sf={sf} bw={bw}");
                variants.push((m, label));
            }
        }
    }
    let start = Instant::now();
    let end = start + Duration::from_secs(secs);
    let mut cur = 0usize;
    let tune = |dev: &mut _, m: &ModemConfig| -> Result<()> {
        Radio::configure(dev, m)?;
        Radio::start_rx(dev, None)
    };
    tune(dev, &variants[0].0)?;
    info!(
        slots = variants.len(),
        cycle_s = variants.len() as u64 * dwell,
        secs,
        "IRQ diagnostics (transmit now)"
    );
    let mut slot_started = Instant::now();
    while Instant::now() < end {
        if variants.len() > 1 && slot_started.elapsed() >= Duration::from_secs(dwell) {
            cur = (cur + 1) % variants.len();
            tune(dev, &variants[cur].0)?;
            slot_started = Instant::now();
        }
        let f = dev.poll_irq()?;
        if f.0 != 0 {
            let rssi = dev.rssi_now()?;
            println!(
                "{:7.3}s {} rssi={:6.1} {}",
                start.elapsed().as_secs_f64(),
                variants[cur].1,
                rssi,
                irq_names(f)
            );
            if f.has(IrqFlags::RX_DONE) {
                let pkt = dev.read_packet(f)?;
                println!(
                    "         packet len={} rssi={:.1} snr={:.1} crc={} {}",
                    pkt.data.len(),
                    pkt.rssi_dbm,
                    pkt.snr_db,
                    if pkt.crc_ok { "ok" } else { "BAD" },
                    hex(&pkt.data)
                );
            }
        }
        std::thread::sleep(Duration::from_micros(500));
    }
    dev.standby()
}

fn run(
    dev: Sx126x<PiHal>,
    cfg: &Config,
    names: &[String],
    secs: Option<u64>,
    stats_secs: u64,
    rx_symbols: u32,
) -> Result<()> {
    let names: Vec<String> = if names.is_empty() {
        cfg.profiles.keys().cloned().collect()
    } else {
        names.to_vec()
    };
    let profiles = names
        .iter()
        .map(|n| {
            Ok(Profile {
                name: n.clone(),
                modem: cfg.profile(n)?.clone(),
            })
        })
        .collect::<Result<Vec<_>>>()?;
    let opts = SchedulerOptions {
        rx_symbols,
        ..Default::default()
    };
    let (sched, mut h) = Scheduler::new(dev, profiles.clone(), opts);
    let shutdown = Arc::new(AtomicBool::new(false));
    let worker = {
        let shutdown = shutdown.clone();
        std::thread::Builder::new()
            .name("radio".into())
            .spawn(move || sched.run(shutdown, Duration::from_secs(stats_secs)))?
    };
    if let Some(secs) = secs {
        let shutdown = shutdown.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_secs(secs));
            shutdown.store(true, Ordering::Relaxed);
        });
    }
    info!(profiles = ?names, "scheduler running");
    // Keep the TX handle alive so the scheduler doesn't see a closed queue.
    let _tx = h.tx;
    while let Some(f) = h.rx.blocking_recv() {
        let name = &profiles[f.profile].name;
        println!(
            "{name:<10} len={:3} rssi={:6.1} snr={:5.1} {} {}",
            f.data.len(),
            f.rssi_dbm,
            f.snr_db,
            describe_frame(name, &f.data),
            hex(&f.data)
        );
    }
    worker.join().expect("radio thread panicked")
}

/// One-line summary of a frame's header, for eyeballing captures.
fn describe_frame(profile: &str, d: &[u8]) -> String {
    match profile {
        "meshtastic" if d.len() >= 16 => {
            let u32le = |i: usize| u32::from_le_bytes([d[i], d[i + 1], d[i + 2], d[i + 3]]);
            format!(
                "[to=!{:08x} from=!{:08x} id={:#010x} hop={}/{} ch={:#04x}]",
                u32le(0),
                u32le(4),
                u32le(8),
                d[12] & 0x07,
                d[12] >> 5,
                d[13]
            )
        }
        "meshcore" if !d.is_empty() => {
            const ROUTES: [&str; 4] = ["tflood", "flood", "direct", "tdirect"];
            const TYPES: [&str; 16] = [
                "req",
                "resp",
                "txt",
                "ack",
                "advert",
                "grp_txt",
                "grp_data",
                "anon_req",
                "path",
                "trace",
                "multipart",
                "type11",
                "type12",
                "type13",
                "type14",
                "raw",
            ];
            format!(
                "[{} {} v{}]",
                ROUTES[usize::from(d[0] & 0x03)],
                TYPES[usize::from((d[0] >> 2) & 0x0F)],
                d[0] >> 6
            )
        }
        _ => String::new(),
    }
}

fn serve(dev: Sx126x<PiHal>, cfg: &Config, no_tx: bool, stats_secs: u64) -> Result<()> {
    if cfg.meshtastic.is_none() && cfg.meshcore.is_none() {
        anyhow::bail!("no bridges configured (add [meshtastic] and/or [meshcore])");
    }
    // One scheduler profile per bridge, in a fixed order.
    let mut profiles: Vec<Profile> = Vec::new();
    let mut add = |name: &str| -> Result<ProfileId> {
        anyhow::ensure!(
            profiles.iter().all(|p| p.name != name),
            "profile {name:?} is used by two bridges"
        );
        profiles.push(Profile {
            name: name.to_owned(),
            modem: cfg.profile(name)?.clone(),
        });
        Ok(profiles.len() - 1)
    };
    let mt = match &cfg.meshtastic {
        Some(c) => Some((add(&c.profile)?, c.clone())),
        None => None,
    };
    let mc = match &cfg.meshcore {
        Some(c) => Some((add(&c.profile)?, c.clone())),
        None => None,
    };
    let (sched, h) = Scheduler::new(dev, profiles.clone(), SchedulerOptions::default());
    let shutdown = Arc::new(AtomicBool::new(false));
    let worker = {
        let shutdown = shutdown.clone();
        std::thread::Builder::new()
            .name("radio".into())
            .spawn(move || sched.run(shutdown, Duration::from_secs(stats_secs)))?
    };
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;
    let result = rt.block_on(async {
        let SchedulerHandles { mut rx, tx, noise } = h;
        let mut bridges = tokio::task::JoinSet::new();
        let mut routes = vec![None; profiles.len()];
        if let Some((id, c)) = mt {
            let (air_tx, air_rx) = tokio::sync::mpsc::unbounded_channel();
            routes[id] = Some(air_tx);
            let bridge = meshtastic::Bridge::new(c, id, &profiles[id].modem, no_tx);
            bridges.spawn(bridge.run(air_rx, tx.clone()));
        }
        if let Some((id, c)) = mc {
            let (air_tx, air_rx) = tokio::sync::mpsc::unbounded_channel();
            routes[id] = Some(air_tx);
            let bridge = meshcore::Bridge::new(
                c,
                id,
                &profiles[id].modem,
                cfg.radio.tx_power_dbm,
                noise.clone(),
                no_tx,
            )?;
            bridges.spawn(bridge.run(air_rx, tx.clone()));
        }
        // The KISS link exists now; let systemd start the hosts.
        notify::ready();
        // Route received frames to the bridge that owns each profile.
        tokio::spawn(async move {
            while let Some(frame) = rx.recv().await {
                if let Some(Some(route)) = routes.get(frame.profile) {
                    let _ = route.send(frame);
                }
            }
        });
        let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
        let r = tokio::select! {
            r = bridges.join_next() => match r {
                Some(Ok(r)) => r.and_then(|()| anyhow::bail!("a bridge stopped")),
                Some(Err(e)) => Err(e.into()),
                None => Ok(()),
            },
            _ = tokio::signal::ctrl_c() => {
                info!("interrupted, shutting down");
                Ok(())
            }
            _ = term.recv() => {
                info!("terminated, shutting down");
                Ok(())
            }
        };
        // Let bridges clean up (the pty link is removed on drop).
        bridges.shutdown().await;
        r
    });
    shutdown.store(true, Ordering::Relaxed);
    worker.join().expect("radio thread panicked")?;
    result
}

/// Validate the bridges' profile references and print a summary.
fn check(cfg: &Config) -> Result<()> {
    let mut bridges = Vec::new();
    if let Some(m) = &cfg.meshtastic {
        cfg.profile(&m.profile)?;
        bridges.push(format!("meshtastic ({})", m.profile));
    }
    if let Some(m) = &cfg.meshcore {
        cfg.profile(&m.profile)?;
        bridges.push(format!("meshcore ({}, {})", m.profile, m.link.display()));
    }
    println!(
        "config OK: profiles {:?}; bridges: {}",
        cfg.profiles.keys().collect::<Vec<_>>(),
        if bridges.is_empty() {
            "none".into()
        } else {
            bridges.join(", ")
        }
    );
    Ok(())
}
