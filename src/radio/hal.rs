//! Board-level I/O used by the SX126x driver: SPI, chip select, BUSY, RESET,
//! DIO1 and the external RF switch.

use std::thread;
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};
use rppal::gpio::{Gpio, InputPin, OutputPin, Trigger};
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

pub struct RppalHal {
    spi: Spi,
    cs: OutputPin,
    busy: InputPin,
    reset: OutputPin,
    dio1: InputPin,
    rxen: Option<OutputPin>,
    txen: Option<OutputPin>,
}

impl RppalHal {
    pub fn open(hw: &RadioHw) -> Result<Self> {
        let bus = match hw.spi_bus {
            0 => Bus::Spi0,
            1 => Bus::Spi1,
            n => bail!("unsupported SPI bus {n}"),
        };
        let spi = Spi::new(bus, SlaveSelect::Ss0, hw.spi_hz, Mode::Mode0)
            .with_context(|| format!("opening SPI bus {}", hw.spi_bus))?;
        let gpio = Gpio::new().context("opening GPIO")?;
        let out = |pin: u8, name: &str| -> Result<OutputPin> {
            Ok(gpio
                .get(pin)
                .with_context(|| format!("GPIO{pin} ({name})"))?
                .into_output_low())
        };
        let mut cs = out(hw.pins.cs, "cs")?;
        cs.set_high();
        let busy = gpio.get(hw.pins.busy).context("busy pin")?.into_input();
        let reset = out(hw.pins.reset, "reset")?;
        let mut dio1 = gpio
            .get(hw.pins.irq)
            .context("irq pin")?
            .into_input_pulldown();
        dio1.set_interrupt(Trigger::RisingEdge, None)
            .context("arming DIO1 interrupt")?;
        let rxen = hw.pins.rxen.map(|p| out(p, "rxen")).transpose()?;
        let txen = hw.pins.txen.map(|p| out(p, "txen")).transpose()?;
        Ok(Self {
            spi,
            cs,
            busy,
            reset,
            dio1,
            rxen,
            txen,
        })
    }
}

impl Hal for RppalHal {
    fn transfer(&mut self, buf: &mut [u8]) -> Result<()> {
        let tx = buf.to_vec();
        self.cs.set_low();
        let res = self.spi.transfer(buf, &tx);
        self.cs.set_high();
        res.context("SPI transfer")?;
        Ok(())
    }

    fn busy(&mut self) -> Result<bool> {
        Ok(self.busy.is_high())
    }

    fn reset(&mut self) -> Result<()> {
        self.reset.set_low();
        thread::sleep(Duration::from_millis(2));
        self.reset.set_high();
        thread::sleep(Duration::from_millis(10));
        Ok(())
    }

    fn wait_dio1(&mut self, timeout: Duration) -> Result<bool> {
        // The edge may already have happened before we got here.
        if self.dio1.is_high() {
            return Ok(true);
        }
        let ev = self
            .dio1
            .poll_interrupt(true, Some(timeout))
            .context("polling DIO1")?;
        Ok(ev.is_some() || self.dio1.is_high())
    }

    fn set_rf_path(&mut self, path: RfPath) -> Result<()> {
        let (rx, tx) = match path {
            RfPath::Off => (false, false),
            RfPath::Rx => (true, false),
            RfPath::Tx => (false, true),
        };
        if let Some(p) = self.rxen.as_mut() {
            p.write(rx.into());
        }
        if let Some(p) = self.txen.as_mut() {
            p.write(tx.into());
        }
        Ok(())
    }
}
