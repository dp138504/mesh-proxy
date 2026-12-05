//! TOML configuration.

use std::collections::BTreeMap;
use std::path::Path;

use anyhow::{Context, Result};
use serde::Deserialize;

use crate::meshcore::MeshCoreConfig;
use crate::meshtastic::MeshtasticConfig;
use crate::radio::ModemConfig;

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    pub radio: RadioHw,
    /// Named modem profiles, e.g. `meshtastic` and `meshcore`.
    pub profiles: BTreeMap<String, ModemConfig>,
    /// Bridge to meshtasticd over UDP multicast.
    pub meshtastic: Option<MeshtasticConfig>,
    /// KISS modem on a pty for a MeshCore host (openhop_repeater).
    pub meshcore: Option<MeshCoreConfig>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RadioHw {
    #[serde(default)]
    pub spi_bus: u8,
    #[serde(default = "default_spi_hz")]
    pub spi_hz: u32,
    pub pins: Pins,
    /// TCXO supply voltage driven from DIO3, in volts (E22 modules: 1.8).
    pub tcxo_voltage: Option<f32>,
    /// How long the chip waits for the TCXO each time it leaves STDBY_RC.
    /// Paid on every CAD, so it directly lengthens the scan cycle.
    #[serde(default = "default_tcxo_delay_us")]
    pub tcxo_delay_us: u32,
    #[serde(default)]
    pub dio2_rf_switch: bool,
    /// SX1262 output power in dBm (-9..=22), before any external PA.
    #[serde(default = "default_tx_power")]
    pub tx_power_dbm: i8,
    #[serde(default = "default_true")]
    pub rx_boosted_gain: bool,
}

/// BCM GPIO numbers.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Pins {
    pub cs: u8,
    pub irq: u8,
    pub busy: u8,
    pub reset: u8,
    pub rxen: Option<u8>,
    pub txen: Option<u8>,
}

fn default_spi_hz() -> u32 {
    8_000_000
}
fn default_tcxo_delay_us() -> u32 {
    5000
}
fn default_tx_power() -> i8 {
    22
}
fn default_true() -> bool {
    true
}

impl Config {
    pub fn load(path: &Path) -> Result<Self> {
        let text =
            std::fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
        Self::parse(&text).with_context(|| format!("parsing {}", path.display()))
    }

    pub fn parse(text: &str) -> Result<Self> {
        let cfg: Config = toml::from_str(text)?;
        for (name, p) in &cfg.profiles {
            p.validate().with_context(|| format!("profile `{name}`"))?;
        }
        anyhow::ensure!(
            (-9..=22).contains(&cfg.radio.tx_power_dbm),
            "tx_power_dbm must be -9..=22"
        );
        Ok(cfg)
    }

    pub fn profile(&self, name: &str) -> Result<&ModemConfig> {
        self.profiles.get(name).with_context(|| {
            let names: Vec<_> = self.profiles.keys().collect();
            format!("no profile `{name}` (have {names:?})")
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const EXAMPLE: &str = include_str!("../mesh-proxy.toml.example");

    #[test]
    fn example_config_parses() {
        let cfg = Config::parse(EXAMPLE).unwrap();
        let mt = cfg.profile("meshtastic").unwrap();
        assert_eq!(mt.frequency_hz, 906_875_000);
        assert_eq!(mt.sync_word, 0x2B);
        assert!(!mt.low_data_rate_optimize()); // SF11/BW250 = 8.2 ms symbols
        let mc = cfg.profile("meshcore").unwrap();
        assert_eq!(mc.sync_word, 0x12);
        assert_eq!(cfg.radio.pins.cs, 21);
        let kiss = cfg.meshcore.unwrap();
        assert_eq!(kiss.profile, "meshcore");
        assert_eq!((kiss.group.as_deref(), kiss.mode), (Some("dialout"), 0o660));
        assert_eq!(
            kiss.link,
            std::path::Path::new("/run/mesh-proxy/meshcore-kiss")
        );
    }

    #[test]
    fn rejects_bad_bandwidth() {
        let bad = EXAMPLE.replace("bandwidth_hz = 250000", "bandwidth_hz = 200000");
        assert!(Config::parse(&bad).is_err());
    }
}
