// SPDX-FileCopyrightText: The LineageOS Project
// SPDX-License-Identifier: Apache-2.0

use std::ffi::CStr;
use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::os::fd::AsRawFd;
use std::path::Path;

use log::{info, warn};

use crate::profiles::EffectStream;

const EV_FF: u16 = 0x15;
const FF_PERIODIC: u16 = 0x51;
const FF_CONSTANT: u16 = 0x52;
const FF_CUSTOM: u16 = 0x5d;
const FF_GAIN: u16 = 0x60;
const FF_CNT: usize = 0x80;

pub const MAX_MAGNITUDE: u16 = 0x7fff;
pub const STRONG_MAGNITUDE: u16 = 0x7fff; // 100% (stock lvl=3, peak 127/127)
pub const MEDIUM_MAGNITUDE: u16 = 0x6666; // 80%  (stock lvl=2, peak 102/127)
pub const LIGHT_MAGNITUDE: u16 = 0x3fff;  // 50%  (stock lvl=1, peak 63/127)
pub const MIN_MAGNITUDE: u16 = 0x0a3d;    // ~8%  (compose low-scale floor)

const SUPPORTED_NAMES: &[&str] = &[
    "aw8697_haptic",
    "aw8695_haptic",
    "aw8624_haptic",
    "awinic_haptic",
    "qcom-hv-haptics",
    "qti-haptics",
    "drv2624:haptics",
];

// Linux ioctl encoding helpers (_IOC / _IOR / _IOW)
const IOC_WRITE: u32 = 1;
const IOC_READ: u32 = 2;

const fn ioc(dir: u32, ty: u8, nr: u8, size: usize) -> libc::c_int {
    ((dir << 30) | ((size as u32) << 16) | ((ty as u32) << 8) | (nr as u32)) as libc::c_int
}

const fn eviocgname(len: usize) -> libc::c_int {
    ioc(IOC_READ, b'E', 0x06, len)
}

const fn eviocgbit(ev: u8, len: usize) -> libc::c_int {
    ioc(IOC_READ, b'E', 0x20 + ev, len)
}

const EVIOCSFF: libc::c_int = ioc(IOC_WRITE, b'E', 0x80, std::mem::size_of::<FfEffect>());
const EVIOCRMFF: libc::c_int = ioc(IOC_WRITE, b'E', 0x81, std::mem::size_of::<libc::c_int>());

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct FfTrigger {
    button: u16,
    interval: u16,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct FfReplay {
    length: u16,
    delay: u16,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct FfEnvelope {
    attack_length: u16,
    attack_level: u16,
    fade_length: u16,
    fade_level: u16,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct FfConstantEffect {
    level: i16,
    envelope: FfEnvelope,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct FfPeriodicEffect {
    waveform: u16,
    period: u16,
    magnitude: i16,
    offset: i16,
    phase: u16,
    envelope: FfEnvelope,
    custom_len: u32,
    custom_data: *const i16,
}

#[repr(C)]
union FfEffectUnion {
    constant: FfConstantEffect,
    periodic: FfPeriodicEffect,
    raw: [u8; 32],
}

#[repr(C)]
struct FfEffect {
    effect_type: u16,
    id: i16,
    direction: u16,
    trigger: FfTrigger,
    replay: FfReplay,
    u: FfEffectUnion,
}

const _: () = assert!(std::mem::size_of::<FfEffect>() == 48);

#[repr(C)]
struct KernelEffectStream {
    effect_id: u32,
    length: u32,
    play_rate_hz: u32,
    data: *const i8,
}

#[repr(C)]
struct InputEvent {
    tv_sec: libc::time_t,
    tv_usec: libc::suseconds_t,
    event_type: u16,
    code: u16,
    value: i32,
}

fn test_bit(bit: u16, bits: &[u8]) -> bool {
    let idx = (bit as usize) / 8;
    let shift = (bit as usize) % 8;
    idx < bits.len() && (bits[idx] & (1u8 << shift)) != 0
}

pub struct InputFfDevice {
    file: Option<File>,
    curr_effect_id: i16,
    curr_magnitude: u16,
    pub support_gain: bool,
    pub support_custom: bool,
    pub resonant_freq_hz: f32,
}

impl InputFfDevice {
    pub fn open() -> Self {
        let mut dev = Self {
            file: None,
            curr_effect_id: -1,
            curr_magnitude: STRONG_MAGNITUDE,
            support_gain: false,
            support_custom: false,
            resonant_freq_hz: Self::read_resonant_freq_hz(),
        };

        let entries = match fs::read_dir("/dev/input") {
            Ok(e) => e,
            Err(e) => {
                warn!("Failed to open /dev/input: {e}");
                return dev;
            }
        };

        for entry in entries.flatten() {
            let path = entry.path();
            if !path
                .file_name()
                .and_then(|n| n.to_str())
                .map(|n| n.starts_with("event"))
                .unwrap_or(false)
            {
                continue;
            }

            let file = match OpenOptions::new().read(true).write(true).open(&path) {
                Ok(f) => f,
                Err(_) => continue,
            };

            let mut name_buf = [0u8; 64];
            let ret = unsafe {
                libc::ioctl(
                    file.as_raw_fd(),
                    eviocgname(name_buf.len()),
                    name_buf.as_mut_ptr(),
                )
            };
            if ret < 0 {
                continue;
            }
            let name = CStr::from_bytes_until_nul(&name_buf)
                .ok()
                .and_then(|s| s.to_str().ok())
                .unwrap_or("");
            if !SUPPORTED_NAMES.contains(&name) {
                continue;
            }

            let mut ff_bits = [0u8; FF_CNT / 8];
            let ret = unsafe {
                libc::ioctl(
                    file.as_raw_fd(),
                    eviocgbit(EV_FF as u8, ff_bits.len()),
                    ff_bits.as_mut_ptr(),
                )
            };
            if ret < 0 {
                continue;
            }

            if test_bit(FF_CONSTANT, &ff_bits) || test_bit(FF_PERIODIC, &ff_bits) {
                dev.support_custom = test_bit(FF_CUSTOM, &ff_bits);
                dev.support_gain = test_bit(FF_GAIN, &ff_bits);
                info!(
                    "Detected haptics device '{}' at {} (custom={}, gain={}, f0={:.1} Hz)",
                    name,
                    path.display(),
                    dev.support_custom,
                    dev.support_gain,
                    dev.resonant_freq_hz
                );
                dev.file = Some(file);
                break;
            }
        }

        if dev.file.is_none() {
            warn!("No supported EV_FF haptics device found in /dev/input");
        }
        dev
    }

    fn read_resonant_freq_hz() -> f32 {
        // AW8695/AW8697 exposes calibrated f0 in deci-Hz (e.g. "1700" -> 170.0 Hz)
        for path in [
            "/sys/class/leds/vibrator/f0",
            "/sys/bus/i2c/devices/11-005a/f0",
        ] {
            if let Ok(s) = fs::read_to_string(Path::new(path)) {
                if let Some(val) = s
                    .split_whitespace()
                    .find_map(|tok| tok.parse::<f32>().ok())
                {
                    if val > 500.0 && val < 4000.0 {
                        return val / 10.0;
                    } else if val > 50.0 && val < 400.0 {
                        return val;
                    }
                }
            }
        }
        170.0
    }

    fn erase_current(&mut self) {
        if self.curr_effect_id < 0 {
            return;
        }
        if let Some(file) = self.file.as_ref() {
            let id = self.curr_effect_id as libc::c_int;
            let _ = unsafe { libc::ioctl(file.as_raw_fd(), EVIOCRMFF, id) };
        }
        self.curr_effect_id = -1;
    }

    fn write_event(&mut self, code: u16, value: i32) -> Result<(), i32> {
        let Some(file) = self.file.as_mut() else {
            return Ok(());
        };
        let ev = InputEvent {
            tv_sec: 0,
            tv_usec: 0,
            event_type: EV_FF,
            code,
            value,
        };
        let bytes = unsafe {
            std::slice::from_raw_parts(
                (&ev as *const InputEvent) as *const u8,
                std::mem::size_of::<InputEvent>(),
            )
        };
        file.write_all(bytes).map_err(|e| e.raw_os_error().unwrap_or(libc::EIO))
    }

    pub fn set_amplitude(&mut self, amplitude: f32) -> Result<(), i32> {
        let clamped = amplitude.clamp(0.0, 1.0);
        let mag = (MIN_MAGNITUDE as f32
            + clamped * ((MAX_MAGNITUDE - MIN_MAGNITUDE) as f32))
            .round() as u16;
        self.curr_magnitude = mag;
        if self.support_gain {
            // Map 0..0x7fff magnitude to 0..0xffff FF_GAIN
            let gain = ((mag as u32) * 0xffff / (MAX_MAGNITUDE as u32)) as i32;
            self.write_event(FF_GAIN, gain)?;
        }
        Ok(())
    }

    pub fn play_constant(&mut self, timeout_ms: i32) -> Result<(), i32> {
        if self.file.is_none() {
            return Ok(());
        }
        self.erase_current();
        if timeout_ms <= 0 {
            return Ok(());
        }

        let mut effect = FfEffect {
            effect_type: FF_CONSTANT,
            id: -1,
            direction: 0,
            trigger: FfTrigger::default(),
            replay: FfReplay {
                length: timeout_ms.min(u16::MAX as i32) as u16,
                delay: 0,
            },
            u: FfEffectUnion {
                constant: FfConstantEffect {
                    // Constant playback amplitude is controlled via FF_GAIN
                    // so setAmplitude() works live without double-scaling.
                    level: MAX_MAGNITUDE as i16,
                    envelope: FfEnvelope::default(),
                },
            },
        };

        let fd = self.file.as_ref().unwrap().as_raw_fd();
        let ret = unsafe { libc::ioctl(fd, EVIOCSFF, &mut effect as *mut FfEffect) };
        if ret < 0 {
            return Err(std::io::Error::last_os_error().raw_os_error().unwrap_or(libc::EIO));
        }
        self.curr_effect_id = effect.id;
        if let Err(e) = self.write_event(effect.id as u16, 1) {
            self.erase_current();
            return Err(e);
        }
        Ok(())
    }

    pub fn play_stream(&mut self, stream: &EffectStream, magnitude: u16) -> Result<i32, i32> {
        if self.file.is_none() {
            return Ok(stream.duration_ms());
        }
        self.erase_current();

        let kstream = KernelEffectStream {
            effect_id: stream.effect_id,
            length: stream.data.len() as u32,
            play_rate_hz: stream.play_rate_hz,
            data: stream.data.as_ptr(),
        };

        let mut effect = FfEffect {
            effect_type: FF_PERIODIC,
            id: -1,
            direction: 0,
            trigger: FfTrigger::default(),
            replay: FfReplay { length: 0, delay: 0 },
            u: FfEffectUnion {
                periodic: FfPeriodicEffect {
                    waveform: FF_CUSTOM,
                    period: 0,
                    magnitude: magnitude.min(MAX_MAGNITUDE) as i16,
                    offset: 0,
                    phase: 0,
                    envelope: FfEnvelope::default(),
                    custom_len: std::mem::size_of::<KernelEffectStream>() as u32,
                    custom_data: (&kstream as *const KernelEffectStream) as *const i16,
                },
            },
        };

        let fd = self.file.as_ref().unwrap().as_raw_fd();
        let ret = unsafe { libc::ioctl(fd, EVIOCSFF, &mut effect as *mut FfEffect) };
        if ret < 0 {
            return Err(std::io::Error::last_os_error().raw_os_error().unwrap_or(libc::EIO));
        }
        self.curr_effect_id = effect.id;
        if let Err(e) = self.write_event(effect.id as u16, 1) {
            self.erase_current();
            return Err(e);
        }
        Ok(stream.duration_ms())
    }

    pub fn off(&mut self) -> Result<(), i32> {
        if self.curr_effect_id >= 0 {
            let id = self.curr_effect_id as u16;
            let _ = self.write_event(id, 0);
            self.erase_current();
        }
        Ok(())
    }
}
