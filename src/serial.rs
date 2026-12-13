//! Serial port settings and opening a port, for consoles of routers,
//! switches and boards.
//!
//! On Windows the port is configured with the Win32 serial functions,
//! declared here directly (no extra library). On Linux, where Oxterm is only
//! developed, it is configured with `stty`.

use std::fmt;
use std::fs::File;

use anyhow::{Result, bail};
use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Parity {
    #[default]
    None,
    Odd,
    Even,
    Mark,
    Space,
}

impl Parity {
    pub const ALL: [Parity; 5] = [
        Parity::None,
        Parity::Odd,
        Parity::Even,
        Parity::Mark,
        Parity::Space,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Parity::None => "None",
            Parity::Odd => "Odd",
            Parity::Even => "Even",
            Parity::Mark => "Mark",
            Parity::Space => "Space",
        }
    }

    /// The letter in "8N1".
    fn letter(self) -> char {
        self.label().chars().next().unwrap_or('N')
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum StopBits {
    #[default]
    #[serde(rename = "1")]
    One,
    #[serde(rename = "1.5")]
    OneAndHalf,
    #[serde(rename = "2")]
    Two,
}

impl StopBits {
    pub const ALL: [StopBits; 3] = [StopBits::One, StopBits::OneAndHalf, StopBits::Two];

    pub fn label(self) -> &'static str {
        match self {
            StopBits::One => "1",
            StopBits::OneAndHalf => "1.5",
            StopBits::Two => "2",
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Flow {
    None,
    /// Software flow control, PuTTY's default.
    #[default]
    XonXoff,
    RtsCts,
    DsrDtr,
}

impl Flow {
    pub const ALL: [Flow; 4] = [Flow::None, Flow::XonXoff, Flow::RtsCts, Flow::DsrDtr];

    pub fn label(self) -> &'static str {
        match self {
            Flow::None => "None",
            Flow::XonXoff => "XON/XOFF",
            Flow::RtsCts => "RTS/CTS",
            Flow::DsrDtr => "DSR/DTR",
        }
    }
}

/// How to talk to a serial port. The defaults are PuTTY's: 9600 baud, 8
/// data bits, no parity, 1 stop bit, XON/XOFF.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct SerialConfig {
    pub speed: u32,
    pub data_bits: u8,
    pub parity: Parity,
    pub stop_bits: StopBits,
    pub flow: Flow,
}

impl Default for SerialConfig {
    fn default() -> Self {
        Self {
            speed: 9600,
            data_bits: 8,
            parity: Parity::None,
            stop_bits: StopBits::One,
            flow: Flow::XonXoff,
        }
    }
}

impl SerialConfig {
    /// Common speeds, for the drop-down list. Others can be typed.
    pub const SPEEDS: [u32; 10] = [
        1200, 2400, 4800, 9600, 19200, 38400, 57600, 115_200, 230_400, 921_600,
    ];

    pub fn validate(&self) -> Result<(), String> {
        if self.speed == 0 {
            return Err("Enter the serial speed (baud rate), e.g. 9600.".into());
        }
        if !(5..=8).contains(&self.data_bits) {
            return Err("Data bits must be 5, 6, 7 or 8.".into());
        }
        Ok(())
    }
}

impl fmt::Display for SerialConfig {
    /// `9600 8N1`, plus the flow control unless it's none.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{} {}{}{}",
            self.speed,
            self.data_bits,
            self.parity.letter(),
            self.stop_bits.label()
        )?;
        if self.flow != Flow::None {
            write!(f, " {}", self.flow.label())?;
        }
        Ok(())
    }
}

/// Open the serial line `line` ("COM3" on Windows, "/dev/ttyUSB0" on
/// Linux) with `config`. Reads return after at most 100 ms, with 0 bytes
/// when nothing arrived, so a reading thread can notice it should stop.
pub fn open(line: &str, config: &SerialConfig) -> Result<File> {
    config.validate().map_err(anyhow::Error::msg)?;
    let line = line.trim();
    if line.is_empty() {
        bail!("no serial line given");
    }
    platform::open(line, config)
}

#[cfg(windows)]
mod platform {
    use std::ffi::c_void;
    use std::fs::{File, OpenOptions};
    use std::os::windows::io::AsRawHandle;

    use anyhow::{Context, Result, bail};

    use super::{Flow, Parity, SerialConfig, StopBits};

    /// Win32 `DCB` (winbase.h). The bit fields of the C struct are the
    /// single `flags` word here.
    #[repr(C)]
    #[derive(Default)]
    struct Dcb {
        dcb_length: u32,
        baud_rate: u32,
        flags: u32,
        w_reserved: u16,
        xon_lim: u16,
        xoff_lim: u16,
        byte_size: u8,
        parity: u8,
        stop_bits: u8,
        xon_char: i8,
        xoff_char: i8,
        error_char: i8,
        eof_char: i8,
        evt_char: i8,
        w_reserved1: u16,
    }

    /// Win32 `COMMTIMEOUTS`.
    #[repr(C)]
    struct CommTimeouts {
        read_interval_timeout: u32,
        read_total_timeout_multiplier: u32,
        read_total_timeout_constant: u32,
        write_total_timeout_multiplier: u32,
        write_total_timeout_constant: u32,
    }

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetCommState(file: *mut c_void, dcb: *mut Dcb) -> i32;
        fn SetCommState(file: *mut c_void, dcb: *const Dcb) -> i32;
        fn SetCommTimeouts(file: *mut c_void, timeouts: *const CommTimeouts) -> i32;
    }

    // DCB flag bits.
    const F_BINARY: u32 = 1 << 0;
    const F_PARITY: u32 = 1 << 1;
    const F_OUTX_CTS_FLOW: u32 = 1 << 2;
    const F_OUTX_DSR_FLOW: u32 = 1 << 3;
    const F_DTR_CONTROL_SHIFT: u32 = 4; // 2 bits
    const F_OUTX: u32 = 1 << 8;
    const F_INX: u32 = 1 << 9;
    const F_RTS_CONTROL_SHIFT: u32 = 12; // 2 bits
    const CONTROL_ENABLE: u32 = 1;
    const CONTROL_HANDSHAKE: u32 = 2;

    pub fn open(line: &str, config: &SerialConfig) -> Result<File> {
        // The \\.\ prefix is required from COM10 on and harmless before.
        let path = if line.starts_with(r"\\.\") {
            line.to_string()
        } else {
            format!(r"\\.\{line}")
        };
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .open(&path)
            .map_err(|e| match e.raw_os_error() {
                Some(2) => anyhow::anyhow!("{line} doesn't exist on this PC"),
                Some(5) => anyhow::anyhow!("{line} is in use by another program"),
                _ => anyhow::Error::new(e).context(format!("could not open {line}")),
            })?;
        let handle = file.as_raw_handle() as *mut c_void;

        let mut dcb = Dcb {
            dcb_length: std::mem::size_of::<Dcb>() as u32,
            ..Default::default()
        };
        // SAFETY: `handle` is an open serial port and `dcb` is a valid,
        // correctly sized DCB that outlives the calls.
        if unsafe { GetCommState(handle, &mut dcb) } == 0 {
            return Err(std::io::Error::last_os_error())
                .with_context(|| format!("{line} is not a serial port"));
        }
        dcb.baud_rate = config.speed;
        dcb.byte_size = config.data_bits;
        dcb.parity = match config.parity {
            Parity::None => 0,
            Parity::Odd => 1,
            Parity::Even => 2,
            Parity::Mark => 3,
            Parity::Space => 4,
        };
        dcb.stop_bits = match config.stop_bits {
            StopBits::One => 0,
            StopBits::OneAndHalf => 1,
            StopBits::Two => 2,
        };
        let mut flags = F_BINARY;
        if config.parity != Parity::None {
            flags |= F_PARITY;
        }
        let (mut dtr, mut rts) = (CONTROL_ENABLE, CONTROL_ENABLE);
        match config.flow {
            Flow::None => {}
            Flow::XonXoff => {
                flags |= F_OUTX | F_INX;
                dcb.xon_char = 0x11;
                dcb.xoff_char = 0x13;
                dcb.xon_lim = 2048;
                dcb.xoff_lim = 512;
            }
            Flow::RtsCts => {
                flags |= F_OUTX_CTS_FLOW;
                rts = CONTROL_HANDSHAKE;
            }
            Flow::DsrDtr => {
                flags |= F_OUTX_DSR_FLOW;
                dtr = CONTROL_HANDSHAKE;
            }
        }
        flags |= dtr << F_DTR_CONTROL_SHIFT;
        flags |= rts << F_RTS_CONTROL_SHIFT;
        dcb.flags = flags;
        // SAFETY: as above.
        if unsafe { SetCommState(handle, &dcb) } == 0 {
            let e = std::io::Error::last_os_error();
            bail!("{line} refused the settings ({e}); check the speed and data bits");
        }

        // Return from a read as soon as anything arrived, or after 100 ms
        // with nothing; never time out writes.
        let timeouts = CommTimeouts {
            read_interval_timeout: u32::MAX,
            read_total_timeout_multiplier: u32::MAX,
            read_total_timeout_constant: 100,
            write_total_timeout_multiplier: 0,
            write_total_timeout_constant: 0,
        };
        // SAFETY: as above.
        if unsafe { SetCommTimeouts(handle, &timeouts) } == 0 {
            return Err(std::io::Error::last_os_error())
                .with_context(|| format!("could not set up {line}"));
        }
        Ok(file)
    }

    #[test]
    fn dcb_has_the_win32_size() {
        assert_eq!(std::mem::size_of::<Dcb>(), 28);
        assert_eq!(std::mem::size_of::<CommTimeouts>(), 20);
    }
}

#[cfg(not(windows))]
mod platform {
    use std::fs::{File, OpenOptions};
    use std::process::Command;

    use anyhow::{Context, Result, bail};

    use super::{Flow, Parity, SerialConfig, StopBits};

    pub fn open(line: &str, config: &SerialConfig) -> Result<File> {
        let mut args: Vec<String> = vec![
            "-F".into(),
            line.into(),
            config.speed.to_string(),
            format!("cs{}", config.data_bits),
            "raw".into(),
            "-echo".into(),
            // Reads return after 0.1 s even with nothing to read.
            "min".into(),
            "0".into(),
            "time".into(),
            "1".into(),
        ];
        args.extend(
            match config.parity {
                Parity::None => vec!["-parenb"],
                Parity::Odd => vec!["parenb", "parodd", "-cmspar"],
                Parity::Even => vec!["parenb", "-parodd", "-cmspar"],
                Parity::Mark => vec!["parenb", "parodd", "cmspar"],
                Parity::Space => vec!["parenb", "-parodd", "cmspar"],
            }
            .into_iter()
            .map(String::from),
        );
        args.push(match config.stop_bits {
            StopBits::One => "-cstopb".into(),
            _ => "cstopb".into(),
        });
        args.extend(
            match config.flow {
                Flow::None | Flow::DsrDtr => vec!["-crtscts", "-ixon", "-ixoff"],
                Flow::XonXoff => vec!["-crtscts", "ixon", "ixoff"],
                Flow::RtsCts => vec!["crtscts", "-ixon", "-ixoff"],
            }
            .into_iter()
            .map(String::from),
        );
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .open(line)
            .with_context(|| format!("could not open {line}"))?;
        let status = Command::new("stty")
            .args(&args)
            .status()
            .context("could not run stty")?;
        if !status.success() {
            bail!("{line} refused the settings");
        }
        Ok(file)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn short_form_and_defaults() {
        let c = SerialConfig::default();
        assert_eq!(c.to_string(), "9600 8N1 XON/XOFF");
        let c = SerialConfig {
            speed: 115_200,
            parity: Parity::Even,
            stop_bits: StopBits::Two,
            flow: Flow::None,
            ..c
        };
        assert_eq!(c.to_string(), "115200 8E2");
        assert!(SerialConfig { data_bits: 9, ..c }.validate().is_err());
    }

    #[test]
    fn saved_in_toml() {
        let c = SerialConfig {
            stop_bits: StopBits::OneAndHalf,
            flow: Flow::RtsCts,
            ..Default::default()
        };
        let text = toml::to_string(&c).unwrap();
        assert!(text.contains("stop_bits = \"1.5\""), "{text}");
        assert!(text.contains("flow = \"rts-cts\""), "{text}");
        assert_eq!(toml::from_str::<SerialConfig>(&text).unwrap(), c);
        // Everything missing means the defaults.
        assert_eq!(
            toml::from_str::<SerialConfig>("").unwrap(),
            SerialConfig::default()
        );
    }
}
