// SPDX-FileCopyrightText: The LineageOS Project
// SPDX-License-Identifier: Apache-2.0

//! Declarative JSON thermal configuration and sensor/cooling classification.

use std::fs;
use std::path::Path;

use android_hardware_thermal::aidl::android::hardware::thermal::{
    CoolingType::CoolingType,
    TemperatureType::TemperatureType,
};
use log::{info, warn};
use serde::Deserialize;

use crate::hysteresis::{nan_thresholds, SEVERITY_COUNT};

pub const DEFAULT_CONFIG_PATH: &str = "/vendor/etc/thermal_info_config.json";

#[derive(Debug, Clone, Deserialize)]
pub struct MonitorConfig {
    #[serde(default = "default_idle_interval_ms")]
    pub idle_interval_ms: u64,
    #[serde(default = "default_warm_interval_ms")]
    pub warm_interval_ms: u64,
    #[serde(default = "default_throttling_interval_ms")]
    pub throttling_interval_ms: u64,
    #[serde(default = "default_warm_margin_c")]
    pub warm_margin_c: f32,
}

fn default_idle_interval_ms() -> u64 { 30_000 }
fn default_warm_interval_ms() -> u64 { 2_000 }
fn default_throttling_interval_ms() -> u64 { 1_000 }
fn default_warm_margin_c() -> f32 { 3.0 }

impl Default for MonitorConfig {
    fn default() -> Self {
        Self {
            idle_interval_ms: default_idle_interval_ms(),
            warm_interval_ms: default_warm_interval_ms(),
            throttling_interval_ms: default_throttling_interval_ms(),
            warm_margin_c: default_warm_margin_c(),
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct ForecastConfig {
    #[serde(default = "default_max_seconds")]
    pub max_seconds: i32,
    #[serde(default = "default_window_seconds")]
    pub window_seconds: u64,
    #[serde(default = "default_rc_tau_seconds")]
    pub rc_tau_seconds: f32,
    #[serde(default = "default_min_slope")]
    pub min_slope_c_per_s: f32,
    #[serde(default = "default_max_slope")]
    pub max_slope_c_per_s: f32,
}

fn default_max_seconds() -> i32 { 60 }
fn default_window_seconds() -> u64 { 120 }
fn default_rc_tau_seconds() -> f32 { 90.0 }
fn default_min_slope() -> f32 { -0.15 }
fn default_max_slope() -> f32 { 0.35 }

impl Default for ForecastConfig {
    fn default() -> Self {
        Self {
            max_seconds: default_max_seconds(),
            window_seconds: default_window_seconds(),
            rc_tau_seconds: default_rc_tau_seconds(),
            min_slope_c_per_s: default_min_slope(),
            max_slope_c_per_s: default_max_slope(),
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct VirtualComponentConfig {
    pub sensor: String,
    pub weight: f32,
}

#[derive(Debug, Clone, Deserialize)]
pub struct VirtualSkinConfig {
    pub name: String,
    #[serde(default = "default_hysteresis")]
    pub hysteresis_c: f32,
    pub hot_thresholds: [Option<f32>; SEVERITY_COUNT],
    #[serde(default)]
    pub cold_thresholds: [Option<f32>; SEVERITY_COUNT],
    #[serde(default)]
    pub clamp_min_sensor: Option<String>,
    pub components: Vec<VirtualComponentConfig>,
}

fn default_hysteresis() -> f32 { 1.0 }

impl Default for VirtualSkinConfig {
    fn default() -> Self {
        Self {
            name: "VIRTUAL-SKIN".to_string(),
            hysteresis_c: 1.5,
            hot_thresholds: [None, Some(38.0), Some(41.0), Some(44.0), Some(47.0), Some(51.0), Some(58.0)],
            cold_thresholds: [None; SEVERITY_COUNT],
            clamp_min_sensor: Some("skin-thermal".to_string()),
            components: vec![
                VirtualComponentConfig { sensor: "skin-thermal".to_string(), weight: 0.55 },
                VirtualComponentConfig { sensor: "skin-pm8150-thermal".to_string(), weight: 0.25 },
                VirtualComponentConfig { sensor: "skin-msm-thermal".to_string(), weight: 0.20 },
            ],
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct SensorOverrideConfig {
    #[serde(default)]
    pub match_exact: Option<String>,
    #[serde(default)]
    pub match_prefix: Option<String>,
    pub sensor_type: String,
    #[serde(default = "default_hysteresis")]
    pub hysteresis_c: f32,
    pub hot_thresholds: [Option<f32>; SEVERITY_COUNT],
    #[serde(default)]
    pub cold_thresholds: [Option<f32>; SEVERITY_COUNT],
}

#[derive(Debug, Clone, Deserialize)]
pub struct ThermalConfig {
    #[serde(default)]
    pub version: u32,
    #[serde(default)]
    pub device: String,
    #[serde(default)]
    pub monitor: MonitorConfig,
    #[serde(default)]
    pub forecast: ForecastConfig,
    #[serde(default)]
    pub virtual_skin: Option<VirtualSkinConfig>,
    #[serde(default)]
    pub sensor_overrides: Vec<SensorOverrideConfig>,
}

impl Default for ThermalConfig {
    fn default() -> Self {
        Self {
            version: 1,
            device: "mainline".to_string(),
            monitor: MonitorConfig::default(),
            forecast: ForecastConfig::default(),
            virtual_skin: Some(VirtualSkinConfig::default()),
            sensor_overrides: Vec::new(),
        }
    }
}

impl ThermalConfig {
    /// Load JSON configuration from `path`, falling back to built-in OnePlus 8T defaults.
    pub fn load_or_default(path: &Path) -> Self {
        match fs::read_to_string(path) {
            Ok(raw) => match serde_json::from_str::<ThermalConfig>(&raw) {
                Ok(cfg) => {
                    info!(
                        "Loaded thermal config v{} for '{}' from {}",
                        cfg.version,
                        cfg.device,
                        path.display()
                    );
                    cfg
                }
                Err(err) => {
                    warn!(
                        "Failed to parse {}: {} — using built-in mainline defaults",
                        path.display(),
                        err
                    );
                    Self::default()
                }
            },
            Err(err) => {
                warn!(
                    "Thermal config {} not readable ({}) — using built-in mainline defaults",
                    path.display(),
                    err
                );
                Self::default()
            }
        }
    }

    /// Classify a sysfs thermal zone type into AIDL `TemperatureType`, thresholds, and hysteresis.
    pub fn classify_zone(&self, zone_type: &str) -> ZoneProfile {
        for rule in &self.sensor_overrides {
            let matched = rule
                .match_exact
                .as_deref()
                .map(|m| m == zone_type)
                .unwrap_or(false)
                || rule
                    .match_prefix
                    .as_deref()
                    .map(|p| zone_type.starts_with(p))
                    .unwrap_or(false);
            if matched {
                return ZoneProfile {
                    sensor_type: parse_temperature_type(&rule.sensor_type),
                    hot_thresholds: opt_array_to_f32(&rule.hot_thresholds),
                    cold_thresholds: opt_array_to_f32(&rule.cold_thresholds),
                    hysteresis_c: rule.hysteresis_c.max(0.0),
                };
            }
        }
        builtin_classify_zone(zone_type)
    }
}

#[derive(Debug, Clone)]
pub struct ZoneProfile {
    pub sensor_type: TemperatureType,
    pub hot_thresholds: [f32; SEVERITY_COUNT],
    pub cold_thresholds: [f32; SEVERITY_COUNT],
    pub hysteresis_c: f32,
}

pub fn opt_array_to_f32(opts: &[Option<f32>; SEVERITY_COUNT]) -> [f32; SEVERITY_COUNT] {
    let mut out = nan_thresholds();
    for (i, v) in opts.iter().enumerate() {
        if let Some(val) = v {
            out[i] = *val;
        }
    }
    out
}

pub fn hot_thresholds(
    light: f32,
    moderate: f32,
    severe: f32,
    critical: f32,
    emergency: f32,
    shutdown: f32,
) -> [f32; SEVERITY_COUNT] {
    [f32::NAN, light, moderate, severe, critical, emergency, shutdown]
}

pub fn parse_temperature_type(s: &str) -> TemperatureType {
    match s.to_ascii_uppercase().as_str() {
        "CPU" => TemperatureType::CPU,
        "GPU" => TemperatureType::GPU,
        "BATTERY" => TemperatureType::BATTERY,
        "SKIN" => TemperatureType::SKIN,
        "USB_PORT" => TemperatureType::USB_PORT,
        "POWER_AMPLIFIER" => TemperatureType::POWER_AMPLIFIER,
        "BCL_VOLTAGE" => TemperatureType::BCL_VOLTAGE,
        "BCL_CURRENT" => TemperatureType::BCL_CURRENT,
        "BCL_PERCENTAGE" => TemperatureType::BCL_PERCENTAGE,
        "NPU" => TemperatureType::NPU,
        "TPU" => TemperatureType::TPU,
        "DISPLAY" => TemperatureType::DISPLAY,
        "MODEM" => TemperatureType::MODEM,
        "SOC" => TemperatureType::SOC,
        "WIFI" => TemperatureType::WIFI,
        "CAMERA" => TemperatureType::CAMERA,
        "FLASHLIGHT" => TemperatureType::FLASHLIGHT,
        "SPEAKER" => TemperatureType::SPEAKER,
        "AMBIENT" => TemperatureType::AMBIENT,
        "POGO" => TemperatureType::POGO,
        _ => TemperatureType::UNKNOWN,
    }
}

pub fn builtin_classify_zone(zone_type: &str) -> ZoneProfile {
    let mut cold = nan_thresholds();
    let (sensor_type, hot, hyst) = if zone_type.starts_with("cpu") || zone_type.starts_with("cluster") {
        (TemperatureType::CPU, hot_thresholds(75.0, 85.0, 90.0, 95.0, 105.0, 110.0), 2.0)
    } else if zone_type.starts_with("gpu") {
        (TemperatureType::GPU, hot_thresholds(75.0, 80.0, 85.0, 90.0, 105.0, 110.0), 2.0)
    } else if zone_type.starts_with("bq28z") || zone_type.contains("batt") {
        cold = hot_thresholds(10.0, 5.0, 0.0, -5.0, -15.0, -20.0);
        (TemperatureType::BATTERY, hot_thresholds(40.0, 43.0, 45.0, 48.0, 52.0, 60.0), 1.0)
    } else if zone_type == "skin-thermal" {
        (TemperatureType::SKIN, hot_thresholds(39.0, 43.0, 46.0, 48.0, 52.0, 60.0), 1.5)
    } else if zone_type == "skin-pm8150-thermal" {
        (TemperatureType::SKIN, hot_thresholds(43.0, 47.0, 51.0, 55.0, 60.0, 70.0), 1.5)
    } else if zone_type == "skin-msm-thermal" {
        (TemperatureType::SKIN, hot_thresholds(48.0, 54.0, 60.0, 63.0, 65.0, 75.0), 2.0)
    } else if zone_type == "conn-thermal" || zone_type.contains("usb") {
        (TemperatureType::USB_PORT, hot_thresholds(50.0, 55.0, 60.0, 65.0, 70.0, 75.0), 2.0)
    } else if zone_type.starts_with("pa") && zone_type.contains("therm") {
        (TemperatureType::POWER_AMPLIFIER, hot_thresholds(f32::NAN, f32::NAN, 65.0, 75.0, 85.0, 95.0), 2.0)
    } else if matches!(zone_type, "npu-thermal" | "compute-thermal" | "q6-hvx-thermal") {
        (TemperatureType::NPU, hot_thresholds(f32::NAN, f32::NAN, 90.0, 95.0, 105.0, 110.0), 2.0)
    } else if zone_type == "wlan-thermal" || zone_type.contains("wifi") {
        (TemperatureType::WIFI, hot_thresholds(f32::NAN, f32::NAN, 90.0, 95.0, 105.0, 110.0), 2.0)
    } else if zone_type == "cam-flash-thermal" {
        (TemperatureType::FLASHLIGHT, hot_thresholds(f32::NAN, f32::NAN, 65.0, 75.0, 85.0, 95.0), 2.0)
    } else if zone_type == "camera-thermal" {
        (TemperatureType::CAMERA, hot_thresholds(f32::NAN, f32::NAN, 90.0, 95.0, 105.0, 110.0), 2.0)
    } else if zone_type.starts_with("pm8150") {
        (TemperatureType::SOC, hot_thresholds(f32::NAN, f32::NAN, 95.0, 115.0, 130.0, 145.0), 2.0)
    } else {
        (TemperatureType::SOC, hot_thresholds(f32::NAN, f32::NAN, 90.0, 95.0, 105.0, 110.0), 2.0)
    };

    ZoneProfile {
        sensor_type,
        hot_thresholds: hot,
        cold_thresholds: cold,
        hysteresis_c: hyst,
    }
}

pub fn classify_cooling_device(cdev_type: &str) -> CoolingType {
    if cdev_type.starts_with("cpufreq")
        || cdev_type.starts_with("cpuidle")
        || cdev_type.contains("cpu")
    {
        CoolingType::CPU
    } else if cdev_type.contains("gpu") {
        CoolingType::GPU
    } else if cdev_type.contains("ath11k")
        || cdev_type.contains("wlan")
        || cdev_type.contains("wifi")
    {
        CoolingType::WIFI
    } else if cdev_type.contains("batt") || cdev_type.contains("chg") {
        CoolingType::BATTERY
    } else if cdev_type.contains("modem") {
        CoolingType::MODEM
    } else if cdev_type.contains("display") || cdev_type.contains("panel") {
        CoolingType::DISPLAY
    } else if cdev_type.contains("fan") {
        CoolingType::FAN
    } else {
        CoolingType::COMPONENT
    }
}
