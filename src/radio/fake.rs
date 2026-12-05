//! Simulated radio for scheduler tests. Keeps a virtual clock and an "air"
//! timeline of packets; CAD/RX/TX advance the clock as the real chip would.

use std::time::Duration;

use anyhow::{bail, Result};

use super::{CadParams, IrqFlags, ModemConfig, Radio, RxPacket};

/// A packet someone else transmits.
#[derive(Debug, Clone)]
pub struct AirPacket {
    pub modem: ModemConfig,
    pub start: Duration,
    pub data: Vec<u8>,
}

impl AirPacket {
    fn preamble_end(&self) -> Duration {
        self.start + self.modem.preamble_time()
    }
    fn end(&self) -> Duration {
        self.start + self.modem.airtime(self.data.len())
    }
    fn matches(&self, m: &ModemConfig) -> bool {
        self.modem.frequency_hz == m.frequency_hz
            && self.modem.bandwidth_hz == m.bandwidth_hz
            && self.modem.spreading_factor == m.spreading_factor
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Transmitted {
    pub modem: ModemConfig,
    pub start: Duration,
    pub data: Vec<u8>,
}

enum Op {
    Idle,
    Cad {
        end: Duration,
        detected: bool,
    },
    Rx {
        end: Duration,
        result: Option<usize>,
    },
    Tx {
        end: Duration,
    },
}

pub struct FakeRadio {
    pub now: Duration,
    pub air: Vec<AirPacket>,
    pub transmitted: Vec<Transmitted>,
    /// Fixed time each CAD takes beyond its symbols (TCXO start, SPI).
    pub cad_overhead: Duration,
    /// Time each configure() takes.
    pub retune_time: Duration,
    cfg: Option<ModemConfig>,
    op: Op,
    last_rx: Option<usize>,
}

impl FakeRadio {
    pub fn new(air: Vec<AirPacket>) -> Self {
        Self {
            now: Duration::ZERO,
            air,
            transmitted: Vec::new(),
            cad_overhead: Duration::from_micros(1300),
            retune_time: Duration::from_micros(300),
            cfg: None,
            op: Op::Idle,
            last_rx: None,
        }
    }

    fn cfg(&self) -> Result<&ModemConfig> {
        match &self.cfg {
            Some(c) => Ok(c),
            None => bail!("not configured"),
        }
    }
}

impl Radio for FakeRadio {
    fn configure(&mut self, cfg: &ModemConfig) -> Result<()> {
        self.cfg = Some(cfg.clone());
        self.now += self.retune_time;
        self.op = Op::Idle;
        Ok(())
    }

    fn start_cad(&mut self, params: CadParams) -> Result<()> {
        let cfg = self.cfg()?.clone();
        // Measured on the E22 (1 ms TCXO): about (N + 0.75) symbols + 1.3 ms,
        // i.e. 23.9 ms at SF11/250k and 6.5 ms at SF7/62.5k for N = 2.
        let dur = cfg.symbol_time().mul_f64(f64::from(params.symbols) + 0.75) + self.cad_overhead;
        let (start, end) = (self.now, self.now + dur);
        // Detected when the whole CAD window sits inside a matching preamble.
        let detected = self
            .air
            .iter()
            .any(|p| p.matches(&cfg) && p.start <= start && end <= p.preamble_end());
        self.op = Op::Cad { end, detected };
        Ok(())
    }

    fn start_rx(&mut self, timeout: Option<Duration>) -> Result<()> {
        let cfg = self.cfg()?.clone();
        // Lock needs a few preamble symbols left when RX starts.
        let lock_margin = cfg.symbol_time() * 4;
        let window_end = timeout.map(|t| self.now + t);
        let hit = self.air.iter().position(|p| {
            p.matches(&cfg)
                && p.preamble_end() >= self.now + lock_margin
                && window_end.is_none_or(|w| p.start <= w)
        });
        self.op = match (hit, window_end) {
            (Some(i), _) => Op::Rx {
                end: self.air[i].end(),
                result: Some(i),
            },
            (None, Some(w)) => Op::Rx {
                end: w,
                result: None,
            },
            (None, None) => Op::Rx {
                end: Duration::MAX,
                result: None,
            },
        };
        Ok(())
    }

    fn start_tx(&mut self, data: &[u8]) -> Result<()> {
        let cfg = self.cfg()?.clone();
        let end = self.now + cfg.airtime(data.len());
        self.transmitted.push(Transmitted {
            modem: cfg,
            start: self.now,
            data: data.to_vec(),
        });
        self.op = Op::Tx { end };
        Ok(())
    }

    fn wait_irq(&mut self, timeout: Duration) -> Result<Option<IrqFlags>> {
        let deadline = self.now + timeout;
        let (end, flags) = match std::mem::replace(&mut self.op, Op::Idle) {
            Op::Idle => {
                self.now = deadline;
                return Ok(None);
            }
            Op::Cad { end, detected } => {
                let mut f = IrqFlags::CAD_DONE;
                if detected {
                    f |= IrqFlags::CAD_DETECTED;
                }
                (end, f)
            }
            Op::Rx { end, result } => {
                self.last_rx = result;
                let f = if result.is_some() {
                    IrqFlags::RX_DONE | IrqFlags::PREAMBLE_DETECTED | IrqFlags::HEADER_VALID
                } else {
                    IrqFlags::TIMEOUT
                };
                (end, f)
            }
            Op::Tx { end } => (end, IrqFlags::TX_DONE),
        };
        if end > deadline {
            self.now = deadline;
            return Ok(None);
        }
        self.now = end;
        Ok(Some(IrqFlags(flags)))
    }

    fn read_packet(&mut self, _irq: IrqFlags) -> Result<RxPacket> {
        let Some(i) = self.last_rx.take() else {
            bail!("no packet")
        };
        Ok(RxPacket {
            data: self.air[i].data.clone(),
            rssi_dbm: -60.0,
            snr_db: 8.0,
            crc_ok: true,
        })
    }

    fn rssi_now(&mut self) -> Result<f32> {
        Ok(-110.0)
    }

    fn delay(&mut self, d: Duration) {
        self.now += d;
    }

    fn standby(&mut self) -> Result<()> {
        self.op = Op::Idle;
        Ok(())
    }

    fn poll_irq(&mut self) -> Result<IrqFlags> {
        Ok(IrqFlags(0))
    }
}
