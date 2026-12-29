// SPDX-FileCopyrightText: The LineageOS Project
// SPDX-License-Identifier: Apache-2.0

//! Linux `/sys/class/thermal` discovery and sysfs reading utilities.

use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};

use android_hardware_thermal::aidl::android::hardware::thermal::{
    CoolingDevice::CoolingDevice,
    CoolingType::CoolingType,
    Temperature::Temperature,
    TemperatureThreshold::TemperatureThreshold,
    TemperatureType::TemperatureType,
    ThrottlingSeverity::ThrottlingSeverity,
};
use log::{error, info};

use crate::config::{classify_cooling_device, hot_thresholds, ThermalConfig};
use crate::hysteresis::{compute_severity, nan_thresholds, SEVERITY_COUNT};

pub const DEFAULT_THERMAL_SYSFS_DIR: &str = "/sys/class/thermal";

#[derive(Debug, Clone)]
pub struct PhysicalSensor {
    pub zone_index: i32,
    pub zone_type: String,
    pub name: String,
    pub sensor_type: TemperatureType,
    pub temp_path: PathBuf,
    pub hot_thresholds: [f32; SEVERITY_COUNT],
    pub cold_thresholds: [f32; SEVERITY_COUNT],
    pub hysteresis_c: f32,
    pub last_temp_c: f32,
    pub last_severity: ThrottlingSeverity,
}

impl PhysicalSensor {
    pub fn read_temperature(&mut self) -> Temperature {
        let temp_c = read_temp_celsius(&self.temp_path).unwrap_or(f32::NAN);
        self.last_temp_c = temp_c;
        let sev = compute_severity(
            temp_c,
            &self.hot_thresholds,
            &self.cold_thresholds,
            self.hysteresis_c,
            self.last_severity,
        );
        self.last_severity = sev;
        Temperature {
            r#type: self.sensor_type,
            name: self.name.clone(),
            value: temp_c,
            throttlingStatus: sev,
        }
    }

    pub fn to_threshold(&self) -> TemperatureThreshold {
        TemperatureThreshold {
            r#type: self.sensor_type,
            name: self.name.clone(),
            hotThrottlingThresholds: self.hot_thresholds.to_vec(),
            coldThrottlingThresholds: self.cold_thresholds.to_vec(),
        }
    }
}

#[derive(Debug, Clone)]
pub struct CoolingEntry {
    pub cdev_index: i32,
    pub name: String,
    pub cdev_type: CoolingType,
    pub cur_state_path: PathBuf,
    pub max_state_path: PathBuf,
    pub max_state: i64,
    pub last_state: i64,
}

impl CoolingEntry {
    pub fn read_cooling(&mut self) -> CoolingDevice {
        let state = read_i64(&self.cur_state_path)
            .filter(|&v| v >= 0)
            .unwrap_or(self.last_state);
        self.last_state = state;
        CoolingDevice {
            r#type: self.cdev_type,
            name: self.name.clone(),
            value: state,
            powerLimitMw: 0,
            powerMw: 0,
            timeWindowMs: 0,
        }
    }
}

pub fn parse_sysfs_index(name: &str, prefix: &str) -> Option<i32> {
    let rest = name.strip_prefix(prefix)?;
    if rest.is_empty() || !rest.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let val: i32 = rest.parse().ok()?;
    if (0..=10_000).contains(&val) {
        Some(val)
    } else {
        None
    }
}

pub fn read_trimmed(path: &Path) -> Option<String> {
    let raw = fs::read_to_string(path).ok()?;
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_string())
    }
}

pub fn read_temp_celsius(path: &Path) -> Option<f32> {
    let raw = read_trimmed(path)?;
    let milli_c: i64 = raw.parse().ok()?;
    let c = (milli_c as f32) / 1000.0;
    c.is_finite().then_some(c)
}

pub fn read_i64(path: &Path) -> Option<i64> {
    let raw = read_trimmed(path)?;
    raw.parse().ok()
}

/// Scans `<sysfs_root>/thermal_zone*` in deterministic numeric index order.
pub fn scan_thermal_zones(sysfs_root: &Path, config: &ThermalConfig) -> Vec<PhysicalSensor> {
    let Ok(entries) = fs::read_dir(sysfs_root) else {
        error!("Failed to open thermal sysfs dir {}", sysfs_root.display());
        return Vec::new();
    };

    let mut zones: Vec<(i32, PathBuf)> = entries
        .flatten()
        .filter_map(|ent| {
            let fname = ent.file_name();
            let idx = parse_sysfs_index(&fname.to_string_lossy(), "thermal_zone")?;
            Some((idx, ent.path()))
        })
        .collect();
    zones.sort_by_key(|(idx, _)| *idx);

    let mut seen: HashSet<(i32, String)> = HashSet::new();
    let mut sensors = Vec::with_capacity(zones.len());
    let mut has_skin = false;

    for (idx, path) in zones {
        let Some(zone_type) = read_trimmed(&path.join("type")) else {
            continue;
        };
        let profile = config.classify_zone(&zone_type);
        let mut name = zone_type.clone();
        if !seen.insert((profile.sensor_type.0, name.clone())) {
            name = format!("{zone_type}_{idx}");
            seen.insert((profile.sensor_type.0, name.clone()));
        }
        if profile.sensor_type == TemperatureType::SKIN {
            has_skin = true;
        }

        let temp_path = path.join("temp");
        let last_temp_c = read_temp_celsius(&temp_path).unwrap_or(f32::NAN);
        let last_severity = compute_severity(
            last_temp_c,
            &profile.hot_thresholds,
            &profile.cold_thresholds,
            profile.hysteresis_c,
            ThrottlingSeverity::NONE,
        );

        sensors.push(PhysicalSensor {
            zone_index: idx,
            zone_type,
            name,
            sensor_type: profile.sensor_type,
            temp_path,
            hot_thresholds: profile.hot_thresholds,
            cold_thresholds: profile.cold_thresholds,
            hysteresis_c: profile.hysteresis_c,
            last_temp_c,
            last_severity,
        });
    }

    // Fallback when booting an older DTB without PMIC ADC-TM skin thermistors.
    if !has_skin {
        if let Some(s) = sensors.iter_mut().find(|s| s.name == "pm8150b-thermal") {
            s.sensor_type = TemperatureType::SKIN;
            s.hot_thresholds = hot_thresholds(45.0, 50.0, 55.0, 60.0, 70.0, 85.0);
            s.cold_thresholds = nan_thresholds();
            s.last_severity = compute_severity(
                s.last_temp_c,
                &s.hot_thresholds,
                &s.cold_thresholds,
                s.hysteresis_c,
                ThrottlingSeverity::NONE,
            );
            info!("No dedicated SKIN thermistor found; promoting pm8150b-thermal as SKIN fallback");
        }
    }

    sensors
}

/// Scans `<sysfs_root>/cooling_device*` in deterministic numeric index order.
pub fn scan_cooling_devices(sysfs_root: &Path) -> Vec<CoolingEntry> {
    let Ok(entries) = fs::read_dir(sysfs_root) else {
        return Vec::new();
    };

    let mut cdevs: Vec<(i32, PathBuf)> = entries
        .flatten()
        .filter_map(|ent| {
            let fname = ent.file_name();
            let idx = parse_sysfs_index(&fname.to_string_lossy(), "cooling_device")?;
            Some((idx, ent.path()))
        })
        .collect();
    cdevs.sort_by_key(|(idx, _)| *idx);

    let mut seen: HashSet<(i32, String)> = HashSet::new();
    let mut out = Vec::with_capacity(cdevs.len());

    for (idx, path) in cdevs {
        let Some(cdev_type_name) = read_trimmed(&path.join("type")) else {
            continue;
        };
        let cdev_type = classify_cooling_device(&cdev_type_name);
        let mut name = cdev_type_name.clone();
        if !seen.insert((cdev_type.0, name.clone())) {
            name = format!("{cdev_type_name}_{idx}");
            seen.insert((cdev_type.0, name.clone()));
        }
        let cur_state_path = path.join("cur_state");
        let max_state_path = path.join("max_state");
        let last_state = read_i64(&cur_state_path).filter(|&v| v >= 0).unwrap_or(0);
        let max_state = read_i64(&max_state_path).filter(|&v| v >= 0).unwrap_or(0);

        out.push(CoolingEntry {
            cdev_index: idx,
            name,
            cdev_type,
            cur_state_path,
            max_state_path,
            max_state,
            last_state,
        });
    }

    out
}
