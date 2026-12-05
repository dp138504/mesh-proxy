//! Board-level I/O used by the SX126x driver: SPI, chip select, BUSY, RESET,
//! DIO1 and the external RF switch.

use std::path::PathBuf;
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};
use gpiocdev::line::{Bias, EdgeDetection, Offset, Value};
use gpiocdev::Request;
use rppal::spi::{Bus, Mode, SlaveSelect, Spi};

use crate::config::RadioHw;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RfPath {
    Off,
    Rx,
    Tx,
}

pub trait Hal {
    /// Full-duplex transfer with CS asserted for the whole buffer.
    fn transfer(&mut self, buf: &mut [u8]) -> Result<()>;
    fn busy(&mut self) -> Result<bool>;
    fn reset(&mut self) -> Result<()>;
    /// Wait for DIO1 to be (or go) high.
    fn wait_dio1(&mut self, timeout: Duration) -> Result<bool>;
    fn set_rf_path(&mut self, path: RfPath) -> Result<()>;

    fn wait_not_busy(&mut self, timeout: Duration) -> Result<()> {
        let start = Instant::now();
        while self.busy()? {
            if start.elapsed() > timeout {
                bail!("SX126x BUSY stuck high for {timeout:?}");
            }
            thread::sleep(Duration::from_micros(50));
        }
        Ok(())
    }
}

/// Labels of the Raspberry Pi header GPIO controllers (Pi 5, Pi 4, older).
const GPIO_LABELS: [&str; 3] = ["pinctrl-rp1", "pinctrl-bcm2711", "pinctrl-bcm2835"];

/// Find the header GPIO controller by label. Its gpiochip number depends on
/// the kernel (6.12.115 on the Pi 5 numbers it 15, earlier kernels 0 or 4).
fn find_header_chip() -> Result<PathBuf> {
    for path in gpiocdev::chip::chips().context("listing GPIO chips")? {
        let info = gpiocdev::Chip::from_path(&path)
            .and_then(|c| c.info())
            .with_context(|| format!("reading {}", path.display()))?;
        if GPIO_LABELS.contains(&info.label.as_str()) {
            return Ok(path);
        }
    }
    bail!("no Raspberry Pi GPIO controller found (looked for {GPIO_LABELS:?})")
}

fn level(high: bool) -> Value {
    if high {
        Value::Active
    } else {
        Value::Inactive
    }
}

pub struct PiHal {
    spi: Spi,
    gpio: Request,
    cs: Offset,
    busy: Offset,
    reset: Offset,
    dio1: Offset,
    rxen: Option<Offset>,
    txen: Option<Offset>,
}

impl PiHal {
    pub fn open(hw: &RadioHw) -> Result<Self> {
        let bus = match hw.spi_bus {
            0 => Bus::Spi0,
            1 => Bus::Spi1,
            n => bail!("unsupported SPI bus {n}"),
        };
        let spi = Spi::new(bus, SlaveSelect::Ss0, hw.spi_hz, Mode::Mode0)
            .with_context(|| format!("opening SPI bus {}", hw.spi_bus))?;

        let chip = find_header_chip()?;
        let p = &hw.pins;
        let (cs, busy, reset, dio1) = (p.cs.into(), p.busy.into(), p.reset.into(), p.irq.into());
        let rxen = p.rxen.map(Offset::from);
        let txen = p.txen.map(Offset::from);
        let mut b = Request::builder();
        b.on_chip(&chip).with_consumer("mesh-proxy");
        b.with_line(cs).as_output(Value::Active);
        b.with_line(reset).as_output(Value::Inactive);
        b.with_line(busy).as_input();
        b.with_line(dio1)
            .as_input()
            .with_bias(Bias::PullDown)
            .with_edge_detection(EdgeDetection::RisingEdge);
        for line in rxen.into_iter().chain(txen) {
            b.with_line(line).as_output(Value::Inactive);
        }
        let gpio = b
            .request()
            .with_context(|| format!("requesting GPIO lines on {}", chip.display()))?;
        Ok(Self {
            spi,
            gpio,
            cs,
            busy,
            reset,
            dio1,
            rxen,
            txen,
        })
    }

    fn set(&self, line: Offset, high: bool) -> Result<()> {
        self.gpio
            .set_value(line, level(high))
            .with_context(|| format!("setting GPIO{line}"))
    }

    fn high(&self, line: Offset) -> Result<bool> {
        let v = self
            .gpio
            .value(line)
            .with_context(|| format!("reading GPIO{line}"))?;
        Ok(v == Value::Active)
    }

    /// Discard queued DIO1 edges.
    fn drain_edges(&self) -> Result<()> {
        while self.gpio.has_edge_event()? {
            self.gpio.read_edge_event()?;
        }
        Ok(())
    }
}

impl Hal for PiHal {
    fn transfer(&mut self, buf: &mut [u8]) -> Result<()> {
        let tx = buf.to_vec();
        self.set(self.cs, false)?;
        let res = self.spi.transfer(buf, &tx);
        self.set(self.cs, true)?;
        res.context("SPI transfer")?;
        Ok(())
    }

    fn busy(&mut self) -> Result<bool> {
        self.high(self.busy)
    }

    fn reset(&mut self) -> Result<()> {
        self.set(self.reset, false)?;
        thread::sleep(Duration::from_millis(2));
        self.set(self.reset, true)?;
        thread::sleep(Duration::from_millis(10));
        Ok(())
    }

    fn wait_dio1(&mut self, timeout: Duration) -> Result<bool> {
        // Edges left over from earlier operations mean nothing now. Check
        // the level after draining: the edge may already have happened.
        self.drain_edges()?;
        if self.high(self.dio1)? {
            return Ok(true);
        }
        let edge = self
            .gpio
            .wait_edge_event(timeout)
            .context("waiting for DIO1")?;
        self.drain_edges()?;
        Ok(edge || self.high(self.dio1)?)
    }

    fn set_rf_path(&mut self, path: RfPath) -> Result<()> {
        let (rx, tx) = match path {
            RfPath::Off => (false, false),
            RfPath::Rx => (true, false),
            RfPath::Tx => (false, true),
        };
        if let Some(l) = self.rxen {
            self.set(l, rx)?;
        }
        if let Some(l) = self.txen {
            self.set(l, tx)?;
        }
        Ok(())
    }
}
