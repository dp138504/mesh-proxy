//! Minimal SX1262 driver: LoRa only, enough for RX, TX and CAD.
//! Opcodes and register addresses are from the Semtech SX1261/2 datasheet
//! rev 2.1; errata fixes from section 15.

use std::thread;
use std::time::Duration;

use anyhow::{bail, Result};
use tracing::debug;

use super::hal::{Hal, RfPath};
use super::{CadParams, IrqFlags, ModemConfig, Radio, RxPacket};
use crate::config::RadioHw;

mod op {
    pub const SET_STANDBY: u8 = 0x80;
    pub const SET_RX: u8 = 0x82;
    pub const SET_TX: u8 = 0x83;
    pub const SET_RF_FREQUENCY: u8 = 0x86;
    pub const SET_CAD_PARAMS: u8 = 0x88;
    pub const CALIBRATE: u8 = 0x89;
    pub const SET_PACKET_TYPE: u8 = 0x8A;
    pub const SET_MODULATION_PARAMS: u8 = 0x8B;
    pub const SET_PACKET_PARAMS: u8 = 0x8C;
    pub const SET_TX_PARAMS: u8 = 0x8E;
    pub const SET_BUFFER_BASE_ADDRESS: u8 = 0x8F;
    pub const SET_PA_CONFIG: u8 = 0x95;
    pub const SET_REGULATOR_MODE: u8 = 0x96;
    pub const SET_DIO3_AS_TCXO_CTRL: u8 = 0x97;
    pub const CALIBRATE_IMAGE: u8 = 0x98;
    pub const SET_DIO2_AS_RF_SWITCH_CTRL: u8 = 0x9D;
    pub const SET_CAD: u8 = 0xC5;
    pub const STOP_TIMER_ON_PREAMBLE: u8 = 0x9F;
    pub const GET_STATUS: u8 = 0xC0;
    pub const SET_DIO_IRQ_PARAMS: u8 = 0x08;
    pub const CLEAR_IRQ_STATUS: u8 = 0x02;
    pub const CLEAR_DEVICE_ERRORS: u8 = 0x07;
    pub const WRITE_REGISTER: u8 = 0x0D;
    pub const WRITE_BUFFER: u8 = 0x0E;
    pub const GET_IRQ_STATUS: u8 = 0x12;
    pub const GET_RX_BUFFER_STATUS: u8 = 0x13;
    pub const GET_PACKET_STATUS: u8 = 0x14;
    pub const GET_RSSI_INST: u8 = 0x15;
    pub const GET_DEVICE_ERRORS: u8 = 0x17;
    pub const READ_REGISTER: u8 = 0x1D;
    pub const READ_BUFFER: u8 = 0x1E;
}

mod reg {
    pub const IQ_POLARITY: u16 = 0x0736;
    pub const LORA_SYNC_WORD: u16 = 0x0740;
    pub const TX_MODULATION: u16 = 0x0889;
    pub const RX_GAIN: u16 = 0x08AC;
    pub const TX_CLAMP: u16 = 0x08D8;
    pub const OCP: u16 = 0x08E7;
}

const BUSY_TIMEOUT: Duration = Duration::from_millis(100);
const IRQ_ALL: u16 = 0x03FF;
/// Only operation-ending events wake DIO1; intermediate ones (preamble,
/// header valid) stay readable in the status register but don't interrupt.
const IRQ_DIO1: u16 = IrqFlags::TX_DONE
    | IrqFlags::RX_DONE
    | IrqFlags::HEADER_ERR
    | IrqFlags::CRC_ERR
    | IrqFlags::CAD_DONE
    | IrqFlags::TIMEOUT;
const PACKET_TYPE_LORA: u8 = 0x01;

/// Datasheet table 13-47 bandwidth codes.
fn bw_code(hz: u32) -> u8 {
    match hz {
        7_810 => 0x00,
        10_420 => 0x08,
        15_630 => 0x01,
        20_830 => 0x09,
        31_250 => 0x02,
        41_670 => 0x0A,
        62_500 => 0x03,
        125_000 => 0x04,
        250_000 => 0x05,
        500_000 => 0x06,
        _ => unreachable!("Bandwidth is validated on construction"),
    }
}

/// RadioLib's mapping of a one-byte sync word to the two SX126x registers.
pub fn sync_word_regs(sw: u8) -> [u8; 2] {
    [(sw & 0xF0) | 0x04, ((sw & 0x0F) << 4) | 0x04]
}

pub fn frequency_reg(hz: u32) -> u32 {
    ((u64::from(hz) << 25) / 32_000_000) as u32
}

/// Image calibration band (datasheet table 9-2).
fn image_cal(hz: u32) -> [u8; 2] {
    match hz {
        902_000_000.. => [0xE1, 0xE9],
        863_000_000.. => [0xD7, 0xDB],
        779_000_000.. => [0xC1, 0xC5],
        470_000_000.. => [0x75, 0x81],
        _ => [0x6B, 0x6F],
    }
}

fn tcxo_code(volts: f32) -> Result<u8> {
    const TABLE: [(f32, u8); 8] = [
        (1.6, 0),
        (1.7, 1),
        (1.8, 2),
        (2.2, 3),
        (2.4, 4),
        (2.7, 5),
        (3.0, 6),
        (3.3, 7),
    ];
    TABLE
        .iter()
        .find(|(v, _)| (v - volts).abs() < 0.01)
        .map(|(_, c)| *c)
        .ok_or_else(|| anyhow::anyhow!("unsupported TCXO voltage {volts}"))
}

/// Convert a duration to the chip's 15.625 µs timer steps (24 bit).
fn timer_steps(d: Duration) -> [u8; 3] {
    let steps = (d.as_micros() * 64 / 1000).min(0xFF_FFFE) as u32;
    [(steps >> 16) as u8, (steps >> 8) as u8, steps as u8]
}

#[derive(Debug)]
pub struct ProbeInfo {
    pub status: u8,
    pub sync_word_reg: [u8; 2],
    pub device_errors: u16,
}

pub struct Sx126x<H: Hal> {
    hal: H,
    cfg: Option<ModemConfig>,
    image_band: Option<[u8; 2]>,
}

impl<H: Hal> Sx126x<H> {
    /// Reset and initialise the chip for LoRa operation.
    pub fn new(mut hal: H, hw: &RadioHw) -> Result<Self> {
        hal.set_rf_path(RfPath::Off)?;
        hal.reset()?;
        hal.wait_not_busy(BUSY_TIMEOUT)?;
        let mut dev = Self {
            hal,
            cfg: None,
            image_band: None,
        };
        dev.cmd(op::SET_STANDBY, &[0x00])?;
        if let Some(v) = hw.tcxo_voltage {
            let [d0, d1, d2] = timer_steps(Duration::from_micros(hw.tcxo_delay_us.into()));
            dev.cmd(op::SET_DIO3_AS_TCXO_CTRL, &[tcxo_code(v)?, d0, d1, d2])?;
            // TCXO change requires a full recalibration.
            dev.cmd(op::CALIBRATE, &[0x7F])?;
            thread::sleep(Duration::from_millis(5));
            dev.hal.wait_not_busy(BUSY_TIMEOUT)?;
        }
        dev.cmd(op::CLEAR_DEVICE_ERRORS, &[0x00, 0x00])?;
        dev.cmd(op::SET_REGULATOR_MODE, &[0x01])?; // DC-DC
        if hw.dio2_rf_switch {
            dev.cmd(op::SET_DIO2_AS_RF_SWITCH_CTRL, &[0x01])?;
        }
        dev.cmd(op::SET_PACKET_TYPE, &[PACKET_TYPE_LORA])?;
        dev.cmd(op::SET_BUFFER_BASE_ADDRESS, &[0x00, 0x00])?;
        // SX1262 high-power PA, up to +22 dBm.
        dev.cmd(op::SET_PA_CONFIG, &[0x04, 0x07, 0x00, 0x01])?;
        dev.cmd(op::SET_TX_PARAMS, &[hw.tx_power_dbm as u8, 0x04])?; // 200 µs ramp
        dev.write_reg(reg::OCP, &[0x38])?; // 140 mA
                                           // Errata 15.2: better resistance to antenna mismatch.
        let clamp = dev.read_reg(reg::TX_CLAMP, 1)?[0];
        dev.write_reg(reg::TX_CLAMP, &[clamp | 0x1E])?;
        if hw.rx_boosted_gain {
            dev.write_reg(reg::RX_GAIN, &[0x96])?;
        }
        let [m1, m0] = IRQ_ALL.to_be_bytes();
        let [d1, d0] = IRQ_DIO1.to_be_bytes();
        dev.cmd(op::SET_DIO_IRQ_PARAMS, &[m1, m0, d1, d0, 0, 0, 0, 0])?;
        dev.cmd(op::CLEAR_IRQ_STATUS, &[m1, m0])?;
        // RX timeouts then only bound the wait for a preamble: once one is
        // detected the frame is received in full. Keeps CAD false positives cheap.
        dev.cmd(op::STOP_TIMER_ON_PREAMBLE, &[0x01])?;
        Ok(dev)
    }

    /// Read identifying state, to check the chip is wired up.
    pub fn probe(&mut self) -> Result<ProbeInfo> {
        let status = self.read_cmd(op::GET_STATUS, 0)?.0;
        let sw = self.read_reg(reg::LORA_SYNC_WORD, 2)?;
        let errs = self.read_cmd(op::GET_DEVICE_ERRORS, 2)?.1;
        Ok(ProbeInfo {
            status,
            sync_word_reg: [sw[0], sw[1]],
            device_errors: u16::from_be_bytes([errs[0], errs[1]]),
        })
    }

    fn cmd(&mut self, opcode: u8, params: &[u8]) -> Result<()> {
        self.hal.wait_not_busy(BUSY_TIMEOUT)?;
        let mut buf = Vec::with_capacity(params.len() + 1);
        buf.push(opcode);
        buf.extend_from_slice(params);
        self.hal.transfer(&mut buf)
    }

    /// Issue a Get* command; returns (status byte, `n` data bytes).
    fn read_cmd(&mut self, opcode: u8, n: usize) -> Result<(u8, Vec<u8>)> {
        self.hal.wait_not_busy(BUSY_TIMEOUT)?;
        let mut buf = vec![0u8; n + 2];
        buf[0] = opcode;
        self.hal.transfer(&mut buf)?;
        Ok((buf[1], buf[2..].to_vec()))
    }

    fn write_reg(&mut self, addr: u16, data: &[u8]) -> Result<()> {
        let mut p = addr.to_be_bytes().to_vec();
        p.extend_from_slice(data);
        self.cmd(op::WRITE_REGISTER, &p)
    }

    fn read_reg(&mut self, addr: u16, n: usize) -> Result<Vec<u8>> {
        self.hal.wait_not_busy(BUSY_TIMEOUT)?;
        let [a1, a0] = addr.to_be_bytes();
        let mut buf = vec![0u8; n + 4];
        buf[..3].copy_from_slice(&[op::READ_REGISTER, a1, a0]);
        self.hal.transfer(&mut buf)?;
        Ok(buf[4..].to_vec())
    }

    fn packet_params(&mut self, payload_len: u8) -> Result<()> {
        let Some(cfg) = self.cfg.as_ref() else {
            bail!("radio not configured")
        };
        let [p1, p0] = cfg.preamble_len.to_be_bytes();
        let params = [
            p1,
            p0,
            0x00,
            payload_len,
            cfg.crc.into(),
            cfg.invert_iq.into(),
        ];
        let invert_iq = cfg.invert_iq;
        self.cmd(op::SET_PACKET_PARAMS, &params)?;
        // Errata 15.4: fix IQ polarity setting.
        let iq = self.read_reg(reg::IQ_POLARITY, 1)?[0];
        let iq = if invert_iq { iq & !0x04 } else { iq | 0x04 };
        self.write_reg(reg::IQ_POLARITY, &[iq])
    }

    fn clear_irq(&mut self) -> Result<()> {
        self.cmd(op::CLEAR_IRQ_STATUS, &IRQ_ALL.to_be_bytes())
    }
}

impl<H: Hal> Radio for Sx126x<H> {
    fn configure(&mut self, cfg: &ModemConfig) -> Result<()> {
        // STDBY_XOSC keeps the TCXO powered, so the RX/TX/CAD that follows
        // starts without waiting out the TCXO delay again.
        self.cmd(op::SET_STANDBY, &[0x01])?;
        self.hal.set_rf_path(RfPath::Off)?;
        let band = image_cal(cfg.frequency_hz);
        if self.image_band != Some(band) {
            self.cmd(op::CALIBRATE_IMAGE, &band)?;
            self.image_band = Some(band);
        }
        self.cmd(
            op::SET_RF_FREQUENCY,
            &frequency_reg(cfg.frequency_hz).to_be_bytes(),
        )?;
        let mod_params = [
            cfg.spreading_factor,
            bw_code(cfg.bandwidth_hz.hz()),
            cfg.coding_rate - 4,
            cfg.low_data_rate_optimize().into(),
        ];
        self.cmd(op::SET_MODULATION_PARAMS, &mod_params)?;
        // Errata 15.1: modulation quality with 500 kHz bandwidth.
        let tx_mod = self.read_reg(reg::TX_MODULATION, 1)?[0];
        let tx_mod = if cfg.bandwidth_hz.hz() == 500_000 {
            tx_mod & !0x04
        } else {
            tx_mod | 0x04
        };
        self.write_reg(reg::TX_MODULATION, &[tx_mod])?;
        self.write_reg(reg::LORA_SYNC_WORD, &sync_word_regs(cfg.sync_word))?;
        self.cfg = Some(cfg.clone());
        self.packet_params(0xFF)?;
        debug!(
            freq = cfg.frequency_hz,
            sf = cfg.spreading_factor,
            "configured"
        );
        Ok(())
    }

    fn start_cad(&mut self, params: CadParams) -> Result<()> {
        let sym = match params.symbols {
            1 => 0x00,
            2 => 0x01,
            4 => 0x02,
            8 => 0x03,
            16 => 0x04,
            n => bail!("CAD symbol count {n} must be 1, 2, 4, 8 or 16"),
        };
        // Exit mode 0: CAD only, back to standby when done.
        self.cmd(
            op::SET_CAD_PARAMS,
            &[sym, params.det_peak, params.det_min, 0x00, 0, 0, 0],
        )?;
        self.clear_irq()?;
        self.hal.set_rf_path(RfPath::Rx)?;
        self.cmd(op::SET_CAD, &[])
    }

    fn start_rx(&mut self, timeout: Option<Duration>) -> Result<()> {
        self.packet_params(0xFF)?;
        self.clear_irq()?;
        self.hal.set_rf_path(RfPath::Rx)?;
        let t = timeout.map_or([0xFF, 0xFF, 0xFF], timer_steps);
        self.cmd(op::SET_RX, &t)
    }

    fn start_tx(&mut self, data: &[u8]) -> Result<()> {
        let Ok(len) = u8::try_from(data.len()) else {
            bail!("frame of {} bytes exceeds 255", data.len())
        };
        self.packet_params(len)?;
        let mut p = Vec::with_capacity(data.len() + 1);
        p.push(0x00);
        p.extend_from_slice(data);
        self.cmd(op::WRITE_BUFFER, &p)?;
        self.clear_irq()?;
        self.hal.set_rf_path(RfPath::Tx)?;
        self.cmd(op::SET_TX, &[0, 0, 0])
    }

    fn wait_irq(&mut self, timeout: Duration) -> Result<Option<IrqFlags>> {
        if !self.hal.wait_dio1(timeout)? {
            return Ok(None);
        }
        let (_, d) = self.read_cmd(op::GET_IRQ_STATUS, 2)?;
        let flags = u16::from_be_bytes([d[0], d[1]]);
        self.cmd(op::CLEAR_IRQ_STATUS, &flags.to_be_bytes())?;
        Ok((flags != 0).then_some(IrqFlags(flags)))
    }

    fn read_packet(&mut self, irq: IrqFlags) -> Result<RxPacket> {
        let (_, b) = self.read_cmd(op::GET_RX_BUFFER_STATUS, 2)?;
        let (len, start) = (usize::from(b[0]), b[1]);
        self.hal.wait_not_busy(BUSY_TIMEOUT)?;
        let mut buf = vec![0u8; len + 3];
        buf[..2].copy_from_slice(&[op::READ_BUFFER, start]);
        self.hal.transfer(&mut buf)?;
        let (_, s) = self.read_cmd(op::GET_PACKET_STATUS, 3)?;
        Ok(RxPacket {
            data: buf[3..].to_vec(),
            rssi_dbm: -f32::from(s[0]) / 2.0,
            snr_db: f32::from(s[1] as i8) / 4.0,
            crc_ok: !irq.has(IrqFlags::CRC_ERR),
        })
    }

    fn rssi_now(&mut self) -> Result<f32> {
        let (_, d) = self.read_cmd(op::GET_RSSI_INST, 1)?;
        Ok(-f32::from(d[0]) / 2.0)
    }

    fn standby(&mut self) -> Result<()> {
        self.cmd(op::SET_STANDBY, &[0x00])?;
        self.hal.set_rf_path(RfPath::Off)
    }

    fn poll_irq(&mut self) -> Result<IrqFlags> {
        let (_, d) = self.read_cmd(op::GET_IRQ_STATUS, 2)?;
        let flags = u16::from_be_bytes([d[0], d[1]]);
        if flags != 0 {
            self.cmd(op::CLEAR_IRQ_STATUS, &flags.to_be_bytes())?;
        }
        Ok(IrqFlags(flags))
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use super::*;
    use crate::config::Config;

    /// Records every SPI transfer; Get*/Read* commands are answered from
    /// `responses` (bytes copied in after the opcode/header).
    #[derive(Default)]
    struct MockHal {
        sent: Vec<Vec<u8>>,
        responses: HashMap<u8, Vec<u8>>,
        path: Vec<RfPath>,
    }

    impl Hal for MockHal {
        fn transfer(&mut self, buf: &mut [u8]) -> Result<()> {
            self.sent.push(buf.to_vec());
            if let Some(r) = self.responses.get(&buf[0]) {
                let skip = match buf[0] {
                    op::READ_BUFFER => 3,
                    op::READ_REGISTER => 4,
                    _ => 2,
                };
                let n = r.len().min(buf.len() - skip);
                buf[skip..skip + n].copy_from_slice(&r[..n]);
            }
            Ok(())
        }
        fn busy(&mut self) -> Result<bool> {
            Ok(false)
        }
        fn reset(&mut self) -> Result<()> {
            Ok(())
        }
        fn wait_dio1(&mut self, _: Duration) -> Result<bool> {
            Ok(true)
        }
        fn set_rf_path(&mut self, path: RfPath) -> Result<()> {
            self.path.push(path);
            Ok(())
        }
    }

    fn setup() -> (Sx126x<MockHal>, Config) {
        let cfg = Config::parse(include_str!("../../mesh-proxy.toml.example")).unwrap();
        let dev = Sx126x::new(MockHal::default(), &cfg.radio).unwrap();
        (dev, cfg)
    }

    fn sent_with(dev: &Sx126x<MockHal>, opcode: u8) -> Vec<Vec<u8>> {
        dev.hal
            .sent
            .iter()
            .filter(|b| b[0] == opcode)
            .cloned()
            .collect()
    }

    #[test]
    fn frequency_and_sync_word_encoding() {
        assert_eq!(frequency_reg(906_875_000), 0x38AE_0000);
        assert_eq!(sync_word_regs(0x2B), [0x24, 0xB4]);
        assert_eq!(sync_word_regs(0x12), [0x14, 0x24]);
        assert_eq!(sync_word_regs(0x34), [0x34, 0x44]);
    }

    #[test]
    fn init_sets_tcxo_and_pa() {
        let (dev, _) = setup();
        assert_eq!(
            sent_with(&dev, op::SET_DIO3_AS_TCXO_CTRL),
            // 1.8 V, 1000 µs = 64 steps of 15.625 µs
            vec![vec![0x97, 0x02, 0x00, 0x00, 0x40]]
        );
        assert_eq!(timer_steps(Duration::from_millis(5)), [0x00, 0x01, 0x40]);
        assert_eq!(
            sent_with(&dev, op::SET_PA_CONFIG),
            vec![vec![0x95, 0x04, 0x07, 0x00, 0x01]]
        );
        assert_eq!(
            sent_with(&dev, op::SET_TX_PARAMS),
            vec![vec![0x8E, 22, 0x04]]
        );
        assert!(sent_with(&dev, op::SET_DIO2_AS_RF_SWITCH_CTRL).is_empty());
        assert_eq!(
            sent_with(&dev, op::STOP_TIMER_ON_PREAMBLE),
            vec![vec![0x9F, 0x01]]
        );
    }

    #[test]
    fn dio1_only_fires_on_terminal_irqs() {
        let (dev, _) = setup();
        let p = &sent_with(&dev, op::SET_DIO_IRQ_PARAMS)[0];
        assert_eq!(u16::from_be_bytes([p[1], p[2]]), IRQ_ALL);
        let dio1 = u16::from_be_bytes([p[3], p[4]]);
        assert_eq!(
            dio1 & (IrqFlags::PREAMBLE_DETECTED | IrqFlags::HEADER_VALID),
            0
        );
        assert_ne!(dio1 & IrqFlags::RX_DONE, 0);
        assert_ne!(dio1 & IrqFlags::CAD_DONE, 0);
    }

    #[test]
    fn configure_meshtastic_longfast() {
        let (mut dev, cfg) = setup();
        dev.hal.sent.clear();
        dev.configure(cfg.profile("meshtastic").unwrap()).unwrap();
        assert_eq!(
            sent_with(&dev, op::SET_RF_FREQUENCY),
            vec![vec![0x86, 0x38, 0xAE, 0x00, 0x00]]
        );
        assert_eq!(
            sent_with(&dev, op::SET_MODULATION_PARAMS),
            vec![vec![0x8B, 11, 0x05, 0x01, 0x00]]
        );
        assert_eq!(
            sent_with(&dev, op::SET_PACKET_PARAMS),
            vec![vec![0x8C, 0, 16, 0, 0xFF, 1, 0]]
        );
        assert!(dev.hal.sent.contains(&vec![0x0D, 0x07, 0x40, 0x24, 0xB4]));
        assert_eq!(
            sent_with(&dev, op::CALIBRATE_IMAGE),
            vec![vec![0x98, 0xE1, 0xE9]]
        );
    }

    #[test]
    fn image_calibration_only_on_band_change() {
        let (mut dev, cfg) = setup();
        dev.configure(cfg.profile("meshtastic").unwrap()).unwrap();
        dev.configure(cfg.profile("meshcore").unwrap()).unwrap();
        dev.configure(cfg.profile("meshtastic").unwrap()).unwrap();
        assert_eq!(sent_with(&dev, op::CALIBRATE_IMAGE).len(), 1);
    }

    #[test]
    fn ldro_enabled_for_slow_symbols() {
        let (mut dev, cfg) = setup();
        let mut slow = cfg.profile("meshtastic").unwrap().clone();
        slow.spreading_factor = 12;
        slow.bandwidth_hz = crate::radio::Bandwidth::new(125_000).unwrap();
        dev.configure(&slow).unwrap();
        assert_eq!(
            sent_with(&dev, op::SET_MODULATION_PARAMS).last().unwrap()[4],
            1
        );
    }

    #[test]
    fn tx_sets_length_and_rf_path() {
        let (mut dev, cfg) = setup();
        dev.configure(cfg.profile("meshcore").unwrap()).unwrap();
        dev.start_tx(&[1, 2, 3]).unwrap();
        assert_eq!(sent_with(&dev, op::SET_PACKET_PARAMS).last().unwrap()[4], 3);
        assert_eq!(
            sent_with(&dev, op::WRITE_BUFFER),
            vec![vec![0x0E, 0x00, 1, 2, 3]]
        );
        assert_eq!(dev.hal.path.last(), Some(&RfPath::Tx));
        assert!(dev.start_tx(&[0u8; 256]).is_err());
    }

    #[test]
    fn cad_and_rx_commands() {
        let (mut dev, cfg) = setup();
        dev.configure(cfg.profile("meshtastic").unwrap()).unwrap();
        dev.start_cad(CadParams::for_sf(11)).unwrap();
        assert_eq!(
            sent_with(&dev, op::SET_CAD_PARAMS),
            vec![vec![0x88, 0x01, 25, 10, 0, 0, 0, 0]]
        );
        assert_eq!(sent_with(&dev, op::SET_CAD), vec![vec![0xC5]]);
        dev.start_rx(Some(Duration::from_millis(1))).unwrap();
        assert_eq!(
            sent_with(&dev, op::SET_RX).last().unwrap(),
            &vec![0x82, 0, 0, 64]
        );
        dev.start_rx(None).unwrap();
        assert_eq!(
            sent_with(&dev, op::SET_RX).last().unwrap(),
            &vec![0x82, 0xFF, 0xFF, 0xFF]
        );
        assert_eq!(dev.hal.path.last(), Some(&RfPath::Rx));
    }

    #[test]
    fn irq_and_packet_readout() {
        let (mut dev, cfg) = setup();
        dev.configure(cfg.profile("meshtastic").unwrap()).unwrap();
        dev.hal
            .responses
            .insert(op::GET_IRQ_STATUS, vec![0x00, 0x02]);
        dev.hal
            .responses
            .insert(op::GET_RX_BUFFER_STATUS, vec![4, 0x10]);
        dev.hal
            .responses
            .insert(op::READ_BUFFER, vec![0xDE, 0xAD, 0xBE, 0xEF]);
        dev.hal
            .responses
            .insert(op::GET_PACKET_STATUS, vec![180, (-20i8) as u8, 170]);
        let irq = dev.wait_irq(Duration::from_millis(1)).unwrap().unwrap();
        assert!(irq.has(IrqFlags::RX_DONE));
        assert!(dev
            .hal
            .sent
            .contains(&vec![op::CLEAR_IRQ_STATUS, 0x00, 0x02]));
        let pkt = dev.read_packet(irq).unwrap();
        assert_eq!(pkt.data, vec![0xDE, 0xAD, 0xBE, 0xEF]);
        assert_eq!(pkt.rssi_dbm, -90.0);
        assert_eq!(pkt.snr_db, -5.0);
        assert!(pkt.crc_ok);
        assert!(sent_with(&dev, op::READ_BUFFER).last().unwrap()[1] == 0x10);
    }
}
