//! Software SPI over WCH CH341 / CH341A UIO bit-bang mode (`1a86:5512`).
//!
//! Uses `CMD_UIO_STREAM` (`0xAB`) over libusb (`rusb`) so the kernel's
//! `spi_ch341` / `ch341` driver is detached automatically and SCK can be
//! throttled below `XTAL1 / 16` via `CMD_UIO_STM_US`.
//!
//! Pin mapping (bit number == CH341 data bit in EPP/I2C/SPI mode):
//!   D0 (CS0)  -> RST   (output)
//!   D3 (DCK)  -> SCK   (output)
//!   D5 (DOUT) -> MOSI  (output)
//!   D7 (DIN)  -> MISO  (input)

use std::cell::RefCell;
use std::fmt;
use std::rc::Rc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use embedded_hal::digital::{self, OutputPin};
use embedded_hal::spi::{self, SpiBus};

const RST: u8 = 1 << 0;
const SCK: u8 = 1 << 3;
const MOSI: u8 = 1 << 5;
const MISO: u8 = 1 << 7;
const DIR_MASK: u8 = RST | SCK | MOSI;

const PLATFORM_HINT: &str = if cfg!(target_os = "windows") {
    "Windows: bind the WinUSB driver to the CH341 (1a86:5512) with Zadig"
} else if cfg!(target_os = "macos") {
    "macOS: another driver may own the device; try sudo or unload it"
} else {
    "Linux: USB permissions? add a udev rule for 1a86:5512 (GROUP=plugdev, MODE=0660)"
};

const CH341_VID: u16 = 0x1A86;
const CH341_PID: u16 = 0x5512;
const EP_OUT: u8 = 0x02;
const EP_IN: u8 = 0x82;
const USB_PACKET: usize = 32;
const TIMEOUT: Duration = Duration::from_secs(1);

// CH341 UIO stream commands.
const CMD_UIO_STREAM: u8 = 0xAB;
const CMD_UIO_STM_IN: u8 = 0x00;
const CMD_UIO_STM_END: u8 = 0x20;
const CMD_UIO_STM_DIR: u8 = 0x40;
const CMD_UIO_STM_OUT: u8 = 0x80;
const CMD_UIO_STM_US: u8 = 0xC0;

#[derive(Debug)]
pub struct Ch341Error(String);

impl fmt::Display for Ch341Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for Ch341Error {}

impl spi::Error for Ch341Error {
    fn kind(&self) -> spi::ErrorKind {
        spi::ErrorKind::Other
    }
}

impl digital::Error for Ch341Error {
    fn kind(&self) -> digital::ErrorKind {
        digital::ErrorKind::Other
    }
}

fn usb_err(what: &str, e: rusb::Error) -> Ch341Error {
    Ch341Error(format!("CH341 {what}: {e}"))
}

/// Packs UIO subcommands into <=32-byte `CMD_UIO_STREAM` packets and tracks
/// how many `CMD_UIO_STM_IN` bytes each batch expects back.
struct UioBatcher {
    packets: Vec<u8>,
    frame_start: usize,
    in_count: usize,
}

impl UioBatcher {
    fn new() -> Self {
        Self {
            packets: vec![CMD_UIO_STREAM],
            frame_start: 0,
            in_count: 0,
        }
    }

    fn current_frame_len(&self) -> usize {
        self.packets.len() - self.frame_start
    }

    /// Returns `false` if `needed` subcommand bytes + `CMD_UIO_STM_END` would
    /// exceed a single 32-byte USB packet.
    fn can_fit(&self, needed: usize) -> bool {
        self.current_frame_len() + needed < USB_PACKET
    }

    fn finish_frame(&mut self) {
        if self.current_frame_len() > 1 {
            self.packets.push(CMD_UIO_STM_END);
        } else {
            self.packets.truncate(self.frame_start);
        }
    }

    fn push_ops(&mut self, ops: &[u8], reads: usize) {
        if !self.can_fit(ops.len()) {
            self.finish_frame();
            self.frame_start = self.packets.len();
            self.packets.push(CMD_UIO_STREAM);
        }
        self.packets.extend_from_slice(ops);
        self.in_count += reads;
    }

    fn finish(mut self) -> (Vec<u8>, usize) {
        self.finish_frame();
        (self.packets, self.in_count)
    }
}

struct Inner {
    dev: rusb::DeviceHandle<rusb::GlobalContext>,
    out: u8,
    half_period_us: u8,
}

impl Inner {
    fn exec_ops(&mut self, ops: &[u8], reads: usize) -> Result<Vec<u8>, Ch341Error> {
        let mut batcher = UioBatcher::new();
        batcher.push_ops(ops, reads);
        let (pkt, want) = batcher.finish();
        self.send_and_read(&pkt, want)
    }

    fn send_and_read(&self, pkt: &[u8], want: usize) -> Result<Vec<u8>, Ch341Error> {
        if pkt.is_empty() {
            return Ok(Vec::new());
        }
        self.dev
            .write_bulk(EP_OUT, pkt, TIMEOUT)
            .map_err(|e| usb_err("bulk write", e))?;

        let mut rx = Vec::with_capacity(want);
        let deadline = Instant::now() + TIMEOUT;
        let mut buf = [0u8; USB_PACKET];
        while rx.len() < want {
            if Instant::now() > deadline {
                return Err(Ch341Error(
                    "CH341: timed out waiting for UIO readback".into(),
                ));
            }
            let n = match self.dev.read_bulk(EP_IN, &mut buf, TIMEOUT) {
                Ok(n) => n,
                Err(rusb::Error::Timeout) => continue,
                Err(e) => return Err(usb_err("bulk read", e)),
            };
            if let Some(payload) = buf.get(..n) {
                rx.extend_from_slice(payload);
            }
        }
        Ok(rx)
    }

    fn spi_transfer(&mut self, tx: &[u8]) -> Result<Vec<u8>, Ch341Error> {
        let rst = self.out & RST;
        let mut samples = Vec::with_capacity(tx.len() * 8);
        let mut batcher = UioBatcher::new();

        for &byte in tx {
            for bit in (0..8).rev() {
                let mosi = if byte >> bit & 1 != 0 { MOSI } else { 0 };
                let lo = CMD_UIO_STM_OUT | rst | mosi; // SCK low: data setup
                let hi = CMD_UIO_STM_OUT | rst | mosi | SCK; // SCK high: target samples MOSI
                let ops_no_delay = [lo, hi, CMD_UIO_STM_IN];
                let ops_with_delay = [
                    lo,
                    CMD_UIO_STM_US | self.half_period_us,
                    hi,
                    CMD_UIO_STM_US | self.half_period_us,
                    CMD_UIO_STM_IN,
                ];
                let ops: &[u8] = if self.half_period_us > 0 {
                    &ops_with_delay
                } else {
                    &ops_no_delay
                };

                if !batcher.can_fit(ops.len()) {
                    let (pkt, want) = batcher.finish();
                    samples.extend_from_slice(&self.send_and_read(&pkt, want)?);
                    batcher = UioBatcher::new();
                }
                batcher.push_ops(ops, 1);
            }
        }

        // Return SCK and MOSI low while keeping RST intact.
        if !batcher.can_fit(1) {
            let (pkt, want) = batcher.finish();
            samples.extend_from_slice(&self.send_and_read(&pkt, want)?);
            batcher = UioBatcher::new();
        }
        batcher.push_ops(&[CMD_UIO_STM_OUT | rst], 0);
        let (pkt, want) = batcher.finish();
        samples.extend_from_slice(&self.send_and_read(&pkt, want)?);
        self.out = rst;

        let mut out = Vec::with_capacity(tx.len());
        for byte_samples in samples.as_chunks::<8>().0 {
            let mut value = 0u8;
            for &s in byte_samples {
                value = (value << 1) | u8::from(s & MISO != 0);
            }
            out.push(value);
        }
        Ok(out)
    }

    fn set_rst(&mut self, high: bool) -> Result<(), Ch341Error> {
        let state = if high {
            self.out | RST
        } else {
            self.out & !RST
        };
        let rx = self.exec_ops(&[CMD_UIO_STM_OUT | state, CMD_UIO_STM_IN], 1)?;
        self.out = state;
        if std::env::var_os("AT89S5X_ISP_TRACE").is_some()
            && let Some(&p) = rx.first()
        {
            eprintln!(
                "trace: drove RST {} -> pins read back: SCK={} MOSI={} MISO={} RST={}",
                if high { "high" } else { "low" },
                p & SCK != 0,
                p & MOSI != 0,
                p & MISO != 0,
                p & RST != 0
            );
        }
        Ok(())
    }
}

impl Drop for Inner {
    fn drop(&mut self) {
        // Drive outputs low and return D0..D5 to inputs before releasing USB.
        let _ = self.exec_ops(&[CMD_UIO_STM_OUT, CMD_UIO_STM_DIR], 0);
        let _ = self.dev.release_interface(0);
    }
}

pub struct Ch341Spi(Rc<RefCell<Inner>>);
pub struct Ch341Rst(Rc<RefCell<Inner>>);

impl spi::ErrorType for Ch341Spi {
    type Error = Ch341Error;
}

impl SpiBus<u8> for Ch341Spi {
    fn read(&mut self, words: &mut [u8]) -> Result<(), Self::Error> {
        let rx = self.0.borrow_mut().spi_transfer(&vec![0u8; words.len()])?;
        words.copy_from_slice(&rx);
        Ok(())
    }

    fn write(&mut self, words: &[u8]) -> Result<(), Self::Error> {
        self.0.borrow_mut().spi_transfer(words).map(|_| ())
    }

    fn transfer(&mut self, read: &mut [u8], write: &[u8]) -> Result<(), Self::Error> {
        let len = read.len().max(write.len());
        let mut tx = write.to_vec();
        tx.resize(len, 0);
        let rx = self.0.borrow_mut().spi_transfer(&tx)?;
        let slice = rx
            .get(..read.len())
            .ok_or_else(|| Ch341Error("short SPI readback".into()))?;
        read.copy_from_slice(slice);
        Ok(())
    }

    fn transfer_in_place(&mut self, words: &mut [u8]) -> Result<(), Self::Error> {
        let rx = self.0.borrow_mut().spi_transfer(words)?;
        words.copy_from_slice(&rx);
        Ok(())
    }

    fn flush(&mut self) -> Result<(), Self::Error> {
        Ok(())
    }
}

impl digital::ErrorType for Ch341Rst {
    type Error = Ch341Error;
}

impl OutputPin for Ch341Rst {
    fn set_low(&mut self) -> Result<(), Self::Error> {
        self.0.borrow_mut().set_rst(false)
    }

    fn set_high(&mut self) -> Result<(), Self::Error> {
        self.0.borrow_mut().set_rst(true)
    }
}

/// Open a CH341 (`1a86:5512`) and return its SPI bus and RST pin.
pub fn open(serial: Option<&str>, clock_hz: u32) -> Result<(Ch341Spi, Ch341Rst)> {
    let mut found = None;
    for device in rusb::devices()
        .context("failed to enumerate USB devices")?
        .iter()
    {
        let Ok(desc) = device.device_descriptor() else {
            continue;
        };
        if desc.vendor_id() != CH341_VID || desc.product_id() != CH341_PID {
            continue;
        }
        let handle = match device.open() {
            Ok(h) => h,
            Err(e) => {
                eprintln!("warning: found a CH341 but could not open it: {e} ({PLATFORM_HINT})");
                continue;
            }
        };
        if let Some(want) = serial
            && handle
                .read_serial_number_string_ascii(&desc)
                .ok()
                .as_deref()
                != Some(want)
        {
            continue;
        }
        found = Some(handle);
        break;
    }
    let dev = found.context("no CH341 (1a86:5512) found or accessible")?;

    match dev.set_auto_detach_kernel_driver(true) {
        Ok(()) | Err(rusb::Error::NotSupported) => {}
        Err(e) => {
            return Err(
                anyhow::Error::new(e).context("failed to enable automatic kernel-driver detach")
            );
        }
    }
    dev.claim_interface(0).with_context(|| {
        format!(
            "failed to claim the USB interface (is another program using it?) ({PLATFORM_HINT})"
        )
    })?;

    let half_period_us = (500_000 / clock_hz.max(1)).min(63) as u8;
    let mut inner = Inner {
        dev,
        out: 0,
        half_period_us,
    };
    inner.exec_ops(&[CMD_UIO_STM_DIR | DIR_MASK, CMD_UIO_STM_OUT], 0)?;
    inner.set_rst(false).map_err(anyhow::Error::new)?;

    let shared = Rc::new(RefCell::new(inner));
    Ok((Ch341Spi(shared.clone()), Ch341Rst(shared)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn batcher_splits_frames_at_usb_packet_limit() {
        let mut b = UioBatcher::new();
        for _ in 0..8 {
            b.push_ops(&[0x80, 0xC5, 0x88, 0xC5, 0x00], 1);
        }
        let (pkt, reads) = b.finish();
        assert_eq!(reads, 8);
        // 6 ops of 5 bytes = 30 bytes + 0xAB + 0x20 = 32 bytes in first frame,
        // remaining 2 ops in second frame.
        assert_eq!(pkt[0], CMD_UIO_STREAM);
        assert_eq!(pkt[31], CMD_UIO_STM_END);
        assert_eq!(pkt[32], CMD_UIO_STREAM);
        assert_eq!(*pkt.last().unwrap(), CMD_UIO_STM_END);
    }
}
