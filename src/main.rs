mod config;
mod radio;

use std::path::PathBuf;
use std::time::{Duration, Instant};

use anyhow::Result;
use clap::{Parser, Subcommand};
use tracing::{info, warn};

use config::Config;
use radio::hal::RppalHal;
use radio::sx126x::Sx126x;
use radio::{CadParams, IrqFlags, Radio};

#[derive(Parser)]
#[command(version, about = "Share one SX1262 between meshtasticd and MeshCore")]
struct Cli {
    #[arg(short, long, default_value = "/etc/mesh-proxy/mesh-proxy.toml")]
    config: PathBuf,
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Reset the radio and print chip status, to check wiring.
    Probe,
    /// Receive continuously on one profile and print every frame.
    Listen {
        #[arg(short, long, default_value = "meshtastic")]
        profile: String,
    },
    /// Run back-to-back CAD on one profile; on detection, try to receive the
    /// frame. Prints hit/packet counts every 10 s.
    Cad {
        #[arg(short, long, default_value = "meshtastic")]
        profile: String,
    },
    /// Transmit one frame (hex) and wait for TX_DONE. This keys the
    /// transmitter on a real mesh channel; use sparingly.
    Tx {
        #[arg(short, long)]
        profile: String,
        hex: String,
    },
}

fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()),
        )
        .init();
    let cli = Cli::parse();
    let cfg = Config::load(&cli.config)?;
    let mut dev = Sx126x::new(RppalHal::open(&cfg.radio)?, &cfg.radio)?;

    match cli.cmd {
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
        Cmd::Listen { profile } => listen(&mut dev, &cfg, &profile)?,
        Cmd::Cad { profile } => cad(&mut dev, &cfg, &profile)?,
        Cmd::Tx { profile, hex } => tx(&mut dev, &cfg, &profile, &hex)?,
    }
    Ok(())
}

fn cad(dev: &mut impl Radio, cfg: &Config, profile: &str) -> Result<()> {
    let modem = cfg.profile(profile)?;
    dev.configure(modem)?;
    let params = CadParams::for_sf(modem.spreading_factor);
    // The RX timer stops once a preamble locks, so this only bounds how long
    // a CAD false positive keeps us listening.
    let rx_timeout = modem.symbol_time() * 8;
    let rx_deadline = modem.symbol_time() * 600; // > longest frame
    info!(profile, ?params, ?rx_timeout, "CAD loop (Ctrl-C to stop)");
    #[derive(Default)]
    struct Stats {
        cads: u64,
        hits: u64,
        pkts: u64,
        crc_err: u64,
        hdr_err: u64,
        timeouts: u64,
        cad_time: Duration,
        rx_time: Duration,
    }
    let mut s = Stats::default();
    let mut last = Instant::now();
    loop {
        let t0 = Instant::now();
        dev.start_cad(params)?;
        let irq = dev.wait_irq(Duration::from_millis(500))?.unwrap_or_default();
        s.cad_time += t0.elapsed();
        s.cads += 1;
        if !irq.has(IrqFlags::CAD_DONE) {
            warn!(irq = format!("{:#06x}", irq.0), "CAD did not complete");
        } else if irq.has(IrqFlags::CAD_DETECTED) {
            s.hits += 1;
            let t1 = Instant::now();
            dev.start_rx(Some(rx_timeout))?;
            match dev.wait_irq(rx_deadline)? {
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
                Some(rx) if rx.has(IrqFlags::TIMEOUT) => s.timeouts += 1,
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
                avg_cad_us = (s.cad_time.as_micros() / u128::from(s.cads.max(1))) as u64,
                rx_ms = s.rx_time.as_millis() as u64,
                "CAD stats"
            );
            s = Stats::default();
            last = Instant::now();
        }
    }
}

fn tx(dev: &mut impl Radio, cfg: &Config, profile: &str, hex: &str) -> Result<()> {
    let data = unhex(hex)?;
    dev.configure(cfg.profile(profile)?)?;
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
    anyhow::ensure!(s.len().is_multiple_of(2), "hex string must have even length");
    (0..s.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&s[i..i + 2], 16).map_err(Into::into))
        .collect()
}

fn listen(dev: &mut impl Radio, cfg: &Config, profile: &str) -> Result<()> {
    let modem = cfg.profile(profile)?;
    dev.configure(modem)?;
    dev.start_rx(None)?;
    info!(profile, freq_hz = modem.frequency_hz, "listening (Ctrl-C to stop)");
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
