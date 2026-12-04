//! Radio abstraction. The scheduler talks to `Radio`; `Sx126x` drives the
//! real chip and tests can substitute a fake.

pub mod hal;
pub mod sx126x;

use std::time::Duration;

use anyhow::{bail, Result};
use serde::Deserialize;

/// LoRa bandwidth, in Hz, restricted to values the SX126x supports.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(try_from = "u32")]
pub struct Bandwidth(u32);

impl Bandwidth {
    pub const SUPPORTED: [u32; 10] = [
        7_810, 10_420, 15_630, 20_830, 31_250, 41_670, 62_500, 125_000, 250_000, 500_000,
    ];

    pub fn new(hz: u32) -> Result<Self> {
        if Self::SUPPORTED.contains(&hz) {
            Ok(Self(hz))
        } else {
            bail!(
                "unsupported LoRa bandwidth {hz} Hz (supported: {:?})",
                Self::SUPPORTED
            )
        }
    }

    pub fn hz(self) -> u32 {
        self.0
    }
}

impl TryFrom<u32> for Bandwidth {
    type Error = anyhow::Error;
    fn try_from(hz: u32) -> Result<Self> {
        Self::new(hz)
    }
}

/// Everything needed to put the modem on one network's channel.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ModemConfig {
    pub frequency_hz: u32,
    pub bandwidth_hz: Bandwidth,
    pub spreading_factor: u8,
    /// Coding rate denominator: 5..=8 for 4/5..4/8.
    pub coding_rate: u8,
    /// One-byte LoRa sync word as used by RadioLib (0x12 private, 0x2B Meshtastic).
    pub sync_word: u8,
    pub preamble_len: u16,
    #[serde(default = "default_true")]
    pub crc: bool,
    #[serde(default)]
    pub invert_iq: bool,
    /// Optional CAD tuning; unset fields use `CadParams::for_sf`.
    #[serde(default)]
    pub cad: CadTuning,
}

#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CadTuning {
    pub symbols: Option<u8>,
    pub det_peak: Option<u8>,
    pub det_min: Option<u8>,
}

fn default_true() -> bool {
    true
}

impl ModemConfig {
    pub fn cad_params(&self) -> CadParams {
        let d = CadParams::for_sf(self.spreading_factor);
        CadParams {
            symbols: self.cad.symbols.unwrap_or(d.symbols),
            det_peak: self.cad.det_peak.unwrap_or(d.det_peak),
            det_min: self.cad.det_min.unwrap_or(d.det_min),
        }
    }

    pub fn validate(&self) -> Result<()> {
        if !(5..=12).contains(&self.spreading_factor) {
            bail!(
                "spreading factor {} out of range 5..=12",
                self.spreading_factor
            );
        }
        if !(5..=8).contains(&self.coding_rate) {
            bail!("coding rate {} out of range 5..=8", self.coding_rate);
        }
        if !(150_000_000..=960_000_000).contains(&self.frequency_hz) {
            bail!("frequency {} Hz out of SX1262 range", self.frequency_hz);
        }
        Ok(())
    }

    /// Duration of one LoRa symbol.
    pub fn symbol_time(&self) -> Duration {
        Duration::from_secs_f64(
            f64::from(1u32 << self.spreading_factor) / f64::from(self.bandwidth_hz.hz()),
        )
    }

    /// Low data rate optimisation is required when symbols exceed 16 ms.
    pub fn low_data_rate_optimize(&self) -> bool {
        self.symbol_time() >= Duration::from_micros(16_380)
    }
}

/// SX126x IRQ bits (datasheet table 13-29). Full map kept for reference.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct IrqFlags(pub u16);

#[allow(dead_code)]
impl IrqFlags {
    pub const TX_DONE: u16 = 1 << 0;
    pub const RX_DONE: u16 = 1 << 1;
    pub const PREAMBLE_DETECTED: u16 = 1 << 2;
    pub const SYNC_WORD_VALID: u16 = 1 << 3;
    pub const HEADER_VALID: u16 = 1 << 4;
    pub const HEADER_ERR: u16 = 1 << 5;
    pub const CRC_ERR: u16 = 1 << 6;
    pub const CAD_DONE: u16 = 1 << 7;
    pub const CAD_DETECTED: u16 = 1 << 8;
    pub const TIMEOUT: u16 = 1 << 9;

    pub fn has(self, bit: u16) -> bool {
        self.0 & bit != 0
    }
}

/// A frame read from the radio.
#[derive(Debug, Clone, PartialEq)]
pub struct RxPacket {
    pub data: Vec<u8>,
    pub rssi_dbm: f32,
    pub snr_db: f32,
    pub crc_ok: bool,
}

/// CAD tuning (see Semtech AN1200.48).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CadParams {
    pub symbols: u8,
    pub det_peak: u8,
    pub det_min: u8,
}

impl CadParams {
    /// Recommended values for 2-symbol CAD per spreading factor.
    pub fn for_sf(sf: u8) -> Self {
        let det_peak = match sf {
            5 | 6 => 21,
            7 => 22,
            8 => 22,
            9 => 23,
            10 => 24,
            11 => 25,
            _ => 28,
        };
        Self {
            symbols: 2,
            det_peak,
            det_min: 10,
        }
    }
}

/// Operations the scheduler needs from a LoRa transceiver.
pub trait Radio {
    /// Retune and reconfigure the modem; leaves the chip in standby.
    fn configure(&mut self, cfg: &ModemConfig) -> Result<()>;
    /// Start a channel activity detection; completion is signalled by CAD_DONE.
    fn start_cad(&mut self, params: CadParams) -> Result<()>;
    /// Start receiving. `None` means continuous RX.
    fn start_rx(&mut self, timeout: Option<Duration>) -> Result<()>;
    /// Load `data` and start transmitting; completion is signalled by TX_DONE.
    fn start_tx(&mut self, data: &[u8]) -> Result<()>;
    /// Block until an IRQ fires or `timeout` elapses; returns and clears the flags.
    fn wait_irq(&mut self, timeout: Duration) -> Result<Option<IrqFlags>>;
    /// Read the last received frame (call after RX_DONE).
    fn read_packet(&mut self, irq: IrqFlags) -> Result<RxPacket>;
    /// Instantaneous RSSI while in RX.
    fn rssi_now(&mut self) -> Result<f32>;
    fn standby(&mut self) -> Result<()>;
    /// Read and clear the IRQ status without waiting on DIO1 (diagnostics:
    /// sees intermediate events that don't drive DIO1).
    fn poll_irq(&mut self) -> Result<IrqFlags>;
}
