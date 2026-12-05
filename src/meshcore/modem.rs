//! MeshCore KISS modem protocol, host-facing side, without I/O.
//!
//! Spec: MeshCore `docs/kiss_modem_protocol.md`; consumer: openhop_core
//! `hardware/kiss_modem_wrapper.py`. The proxy's own profile is
//! authoritative: SetRadio/SetTxPower are acknowledged and logged but do not
//! retune the radio, which is shared with other meshes.

use tracing::{debug, info, warn};

use super::kiss;
use crate::radio::ModemConfig;

const TYPE_DATA: u8 = 0x00;
const TYPE_SETHARDWARE: u8 = 0x06;

const CMD_GET_IDENTITY: u8 = 0x01;
const CMD_SET_RADIO: u8 = 0x09;
const CMD_SET_TX_POWER: u8 = 0x0A;
const CMD_GET_RADIO: u8 = 0x0B;
const CMD_GET_TX_POWER: u8 = 0x0C;
const CMD_GET_CURRENT_RSSI: u8 = 0x0D;
const CMD_IS_CHANNEL_BUSY: u8 = 0x0E;
const CMD_GET_AIRTIME: u8 = 0x0F;
const CMD_GET_NOISE_FLOOR: u8 = 0x10;
const CMD_GET_VERSION: u8 = 0x11;
const CMD_GET_STATS: u8 = 0x12;
const CMD_GET_BATTERY: u8 = 0x13;
const CMD_GET_MCU_TEMP: u8 = 0x14;
const CMD_GET_SENSORS: u8 = 0x15;
const CMD_GET_DEVICE_NAME: u8 = 0x16;
const CMD_PING: u8 = 0x17;
const CMD_REBOOT: u8 = 0x18;
const CMD_SET_SIGNAL_REPORT: u8 = 0x19;
const CMD_GET_SIGNAL_REPORT: u8 = 0x1A;

const RESP_OK: u8 = 0xF0;
const RESP_ERROR: u8 = 0xF1;
const RESP_TX_DONE: u8 = 0xF8;
const RESP_RX_META: u8 = 0xF9;

const ERR_INVALID_LENGTH: u8 = 0x01;
const ERR_NO_CALLBACK: u8 = 0x03;
const ERR_UNKNOWN_CMD: u8 = 0x05;

/// Firmware version we report.
const VERSION: u8 = 1;
const DEVICE_NAME: &str = "mesh-proxy";
const MAX_PACKET: usize = 255;

/// Live radio measurements, supplied by the caller when handling a request.
#[derive(Debug, Clone, Copy, Default)]
pub struct Readings {
    pub noise_floor_dbm: Option<i16>,
    pub current_rssi_dbm: Option<i16>,
    pub channel_busy: bool,
}

/// What the I/O layer should do after a host frame.
#[derive(Debug, PartialEq, Eq)]
pub enum Out {
    /// Bytes to write to the host (already KISS-encoded).
    Reply(Vec<u8>),
    /// A packet to put on air; answer later with [`Modem::tx_done`].
    Transmit(Vec<u8>),
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Stats {
    pub rx: u32,
    pub tx: u32,
    pub errors: u32,
}

pub struct Modem {
    modem: ModemConfig,
    tx_power_dbm: i8,
    signal_report: bool,
    stats: Stats,
}

fn sethw(sub: u8, payload: &[u8]) -> Out {
    let mut p = Vec::with_capacity(payload.len() + 1);
    p.push(sub);
    p.extend_from_slice(payload);
    Out::Reply(kiss::encode(TYPE_SETHARDWARE, &p))
}

fn error(code: u8) -> Out {
    sethw(RESP_ERROR, &[code])
}

fn clamp_i8(v: f32) -> u8 {
    v.round().clamp(-128.0, 127.0) as i8 as u8
}

impl Modem {
    pub fn new(modem: ModemConfig, tx_power_dbm: i8) -> Self {
        Self {
            modem,
            tx_power_dbm,
            signal_report: true,
            stats: Stats::default(),
        }
    }

    #[cfg(test)]
    pub fn stats(&self) -> Stats {
        self.stats
    }

    /// Handle one decoded frame from the host (type byte first).
    pub fn on_host_frame(&mut self, frame: &[u8], r: &Readings) -> Vec<Out> {
        let Some((&type_byte, payload)) = frame.split_first() else {
            return vec![];
        };
        // Port 0 only; 0xFF (Return) has port 15 and is ignored too.
        if type_byte >> 4 != 0 {
            return vec![];
        }
        match type_byte & 0x0F {
            TYPE_DATA => {
                if payload.is_empty() || payload.len() > MAX_PACKET {
                    warn!(len = payload.len(), "dropping data frame of invalid length");
                    self.stats.errors += 1;
                    return vec![error(ERR_INVALID_LENGTH)];
                }
                vec![Out::Transmit(payload.to_vec())]
            }
            TYPE_SETHARDWARE => match payload.split_first() {
                Some((&sub, data)) => vec![self.sethardware(sub, data, r)],
                None => vec![error(ERR_INVALID_LENGTH)],
            },
            // TXDELAY, PERSISTENCE, SLOTTIME, TXTAIL, FULLDUPLEX: no reply.
            // The scheduler does its own listen-before-talk.
            cmd @ 0x01..=0x05 => {
                debug!(cmd, value = ?payload.first(), "ignoring KISS CSMA parameter");
                vec![]
            }
            _ => vec![],
        }
    }

    fn sethardware(&mut self, sub: u8, data: &[u8], r: &Readings) -> Out {
        let m = &self.modem;
        match sub {
            CMD_PING => sethw(sub | 0x80, &[]),
            CMD_GET_VERSION => sethw(sub | 0x80, &[VERSION, 0]),
            CMD_GET_DEVICE_NAME => sethw(sub | 0x80, DEVICE_NAME.as_bytes()),
            CMD_GET_RADIO => {
                let mut p = Vec::with_capacity(10);
                p.extend_from_slice(&m.frequency_hz.to_le_bytes());
                p.extend_from_slice(&m.bandwidth_hz.hz().to_le_bytes());
                p.push(m.spreading_factor);
                p.push(m.coding_rate);
                sethw(sub | 0x80, &p)
            }
            CMD_SET_RADIO => {
                let Ok(b) = <[u8; 10]>::try_from(data) else {
                    return error(ERR_INVALID_LENGTH);
                };
                let freq = u32::from_le_bytes([b[0], b[1], b[2], b[3]]);
                let bw = u32::from_le_bytes([b[4], b[5], b[6], b[7]]);
                let (sf, cr) = (b[8], b[9]);
                let ours = (
                    m.frequency_hz,
                    m.bandwidth_hz.hz(),
                    m.spreading_factor,
                    m.coding_rate,
                );
                if (freq, bw, sf, cr) == ours {
                    info!(freq, bw, sf, cr, "host radio settings match profile");
                } else {
                    warn!(
                        host = ?(freq, bw, sf, cr),
                        profile = ?ours,
                        "host asked for different radio settings; keeping the profile"
                    );
                }
                sethw(RESP_OK, &[])
            }
            CMD_SET_TX_POWER => {
                let Some(&p) = data.first() else {
                    return error(ERR_INVALID_LENGTH);
                };
                if p as i8 != self.tx_power_dbm {
                    warn!(
                        host = p as i8,
                        configured = self.tx_power_dbm,
                        "host asked for different TX power; keeping [radio] tx_power_dbm"
                    );
                }
                sethw(RESP_OK, &[])
            }
            CMD_GET_TX_POWER => sethw(sub | 0x80, &[self.tx_power_dbm as u8]),
            CMD_GET_CURRENT_RSSI => match r.current_rssi_dbm {
                Some(v) => sethw(sub | 0x80, &[clamp_i8(v.into())]),
                None => error(ERR_NO_CALLBACK),
            },
            CMD_GET_NOISE_FLOOR => match r.noise_floor_dbm {
                Some(v) => sethw(sub | 0x80, &v.to_le_bytes()),
                None => error(ERR_NO_CALLBACK),
            },
            CMD_IS_CHANNEL_BUSY => sethw(sub | 0x80, &[u8::from(r.channel_busy)]),
            CMD_GET_AIRTIME => {
                let Some(&len) = data.first() else {
                    return error(ERR_INVALID_LENGTH);
                };
                let ms = u32::try_from(m.airtime(len.into()).as_millis()).unwrap_or(u32::MAX);
                sethw(sub | 0x80, &ms.to_le_bytes())
            }
            CMD_GET_STATS => {
                let s = self.stats;
                let mut p = Vec::with_capacity(12);
                for v in [s.rx, s.tx, s.errors] {
                    p.extend_from_slice(&v.to_le_bytes());
                }
                sethw(sub | 0x80, &p)
            }
            CMD_SET_SIGNAL_REPORT => {
                let Some(&on) = data.first() else {
                    return error(ERR_INVALID_LENGTH);
                };
                self.signal_report = on != 0;
                sethw(
                    CMD_GET_SIGNAL_REPORT | 0x80,
                    &[u8::from(self.signal_report)],
                )
            }
            CMD_GET_SIGNAL_REPORT => sethw(sub | 0x80, &[u8::from(self.signal_report)]),
            CMD_REBOOT => sethw(RESP_OK, &[]),
            CMD_GET_BATTERY | CMD_GET_MCU_TEMP | CMD_GET_SENSORS => error(ERR_NO_CALLBACK),
            // Identity and crypto (0x01..=0x08): the host keeps its own keys.
            CMD_GET_IDENTITY..=0x08 => error(ERR_UNKNOWN_CMD),
            _ => {
                debug!(sub, "unknown SetHardware sub-command");
                error(ERR_UNKNOWN_CMD)
            }
        }
    }

    /// Bytes to send the host for a packet heard on air.
    pub fn on_air(&mut self, data: &[u8], rssi_dbm: f32, snr_db: f32) -> Vec<u8> {
        self.stats.rx = self.stats.rx.wrapping_add(1);
        let mut out = kiss::encode(TYPE_DATA, data);
        if self.signal_report {
            let meta = [RESP_RX_META, clamp_i8(snr_db * 4.0), clamp_i8(rssi_dbm)];
            out.extend(kiss::encode(TYPE_SETHARDWARE, &meta));
        }
        out
    }

    /// Bytes to send the host once a transmission finishes.
    pub fn tx_done(&mut self, ok: bool) -> Vec<u8> {
        if ok {
            self.stats.tx = self.stats.tx.wrapping_add(1);
        } else {
            self.stats.errors = self.stats.errors.wrapping_add(1);
        }
        kiss::encode(TYPE_SETHARDWARE, &[RESP_TX_DONE, u8::from(ok)])
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;

    fn modem() -> Modem {
        let cfg = Config::parse(include_str!("../../mesh-proxy.toml.example")).unwrap();
        Modem::new(cfg.profile("meshcore").unwrap().clone(), 22)
    }

    /// Run one SetHardware request and return the decoded reply frame.
    fn ask(m: &mut Modem, req: &[u8], r: &Readings) -> Vec<u8> {
        let frame = [&[TYPE_SETHARDWARE][..], req].concat();
        let out = m.on_host_frame(&frame, r);
        let [Out::Reply(bytes)] = out.as_slice() else {
            panic!("expected one reply, got {out:?}");
        };
        let mut frames = kiss::Decoder::default().push(bytes);
        assert_eq!(frames.len(), 1);
        frames.remove(0)
    }

    #[test]
    fn handshake_commands() {
        let mut m = modem();
        let r = Readings::default();
        assert_eq!(ask(&mut m, &[CMD_PING], &r), [0x06, 0x97]);
        assert_eq!(ask(&mut m, &[CMD_GET_VERSION], &r), [0x06, 0x91, 1, 0]);
        assert_eq!(ask(&mut m, &[CMD_GET_IDENTITY], &r), [0x06, 0xF1, 0x05]);
        let name = ask(&mut m, &[CMD_GET_DEVICE_NAME], &r);
        assert_eq!(&name[2..], b"mesh-proxy");
    }

    #[test]
    fn radio_settings() {
        let mut m = modem();
        let r = Readings::default();
        // struct.pack("<IIBB", 910525000, 62500, 7, 5)
        let radio = [0x48, 0x82, 0x45, 0x36, 0x24, 0xf4, 0x00, 0x00, 0x07, 0x05];
        assert_eq!(
            ask(&mut m, &[CMD_GET_RADIO], &r),
            [&[0x06, 0x8B][..], &radio].concat()
        );
        let set = [&[CMD_SET_RADIO][..], &radio].concat();
        assert_eq!(ask(&mut m, &set, &r), [0x06, 0xF0]);
        assert_eq!(ask(&mut m, &[CMD_SET_RADIO, 1, 2], &r), [0x06, 0xF1, 0x01]);
        assert_eq!(ask(&mut m, &[CMD_SET_TX_POWER, 14], &r), [0x06, 0xF0]);
        assert_eq!(ask(&mut m, &[CMD_GET_TX_POWER], &r), [0x06, 0x8C, 22]);
    }

    #[test]
    fn measurements() {
        let mut m = modem();
        let none = Readings::default();
        assert_eq!(
            ask(&mut m, &[CMD_GET_NOISE_FLOOR], &none),
            [0x06, 0xF1, 0x03]
        );
        let r = Readings {
            noise_floor_dbm: Some(-112),
            current_rssi_dbm: Some(-100),
            channel_busy: true,
        };
        assert_eq!(
            ask(&mut m, &[CMD_GET_NOISE_FLOOR], &r),
            [&[0x06, 0x90][..], &(-112i16).to_le_bytes()].concat()
        );
        assert_eq!(
            ask(&mut m, &[CMD_GET_CURRENT_RSSI], &r),
            [0x06, 0x8D, (-100i8) as u8]
        );
        assert_eq!(ask(&mut m, &[CMD_IS_CHANNEL_BUSY], &r), [0x06, 0x8E, 1]);
        // 10 bytes at SF7/62.5k: matches ModemConfig::airtime.
        let ms = m.modem.airtime(10).as_millis() as u32;
        assert_eq!(
            ask(&mut m, &[CMD_GET_AIRTIME, 10], &r),
            [&[0x06, 0x8F][..], &ms.to_le_bytes()].concat()
        );
    }

    #[test]
    fn data_round_trip_with_rx_meta() {
        let mut m = modem();
        let r = Readings::default();
        assert_eq!(
            m.on_host_frame(&[0x00, 0x11, 0xC0], &r),
            vec![Out::Transmit(vec![0x11, 0xC0])]
        );
        assert_eq!(m.tx_done(true), kiss::encode(0x06, &[0xF8, 0x01]));

        let bytes = m.on_air(&[0xAA, 0xBB], -96.6, -3.3);
        let frames = kiss::Decoder::default().push(&bytes);
        assert_eq!(frames[0], [0x00, 0xAA, 0xBB]);
        // SNR in quarter dB (-13 = -3.25 dB), then RSSI in dBm.
        assert_eq!(frames[1], [0x06, 0xF9, (-13i8) as u8, (-97i8) as u8]);

        assert_eq!(
            ask(&mut m, &[CMD_SET_SIGNAL_REPORT, 0], &r),
            [0x06, 0x9A, 0]
        );
        let frames = kiss::Decoder::default().push(&m.on_air(&[0xAA], -90.0, 5.0));
        assert_eq!(frames.len(), 1, "no RxMeta when signal report is off");

        m.tx_done(false);
        assert_eq!(
            ask(&mut m, &[CMD_GET_STATS], &r),
            [0x06, 0x92, 2, 0, 0, 0, 1, 0, 0, 0, 1, 0, 0, 0]
        );
    }

    #[test]
    fn rejects_bad_frames_and_ignores_csma_params() {
        let mut m = modem();
        let r = Readings::default();
        assert_eq!(
            m.on_host_frame(&[0x00], &r),
            vec![error(ERR_INVALID_LENGTH)]
        );
        assert!(m.on_host_frame(&[0x01, 5], &r).is_empty());
        assert!(m.on_host_frame(&[0xFF], &r).is_empty());
        assert!(
            m.on_host_frame(&[0x10, 1, 2], &r).is_empty(),
            "port 1 ignored"
        );
        assert_eq!(m.stats().errors, 1);
    }
}
