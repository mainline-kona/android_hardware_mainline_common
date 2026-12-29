// SPDX-FileCopyrightText: The LineageOS Project
// SPDX-License-Identifier: Apache-2.0

//! Declarative JSON configuration for the Mainline Rust PowerStats AIDL V2 HAL.

use std::fs;
use std::path::Path;

use log::{info, warn};
use serde::Deserialize;

pub const DEFAULT_CONFIG_PATH: &str = "/vendor/etc/power_stats_config.json";

#[derive(Debug, Clone, Deserialize)]
pub struct QcomStatsConfig {
    pub sysfs_dir: String,
    #[serde(default = "default_qtimer_hz")]
    pub tick_rate_hz: u64,
}

fn default_qtimer_hz() -> u64 {
    19_200_000
}

#[derive(Debug, Clone, Deserialize)]
pub struct CpuClusterConfig {
    pub name: String,
    pub cpu_index: u32,
}

#[derive(Debug, Clone, Deserialize)]
pub struct DevfreqEntityConfig {
    pub name: String,
    pub sysfs_dir: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct PowerStatsConfig {
    #[serde(default = "default_version")]
    pub version: u32,
    #[serde(default = "default_device")]
    pub device: String,
    #[serde(default)]
    pub qcom_stats: Option<QcomStatsConfig>,
    #[serde(default)]
    pub cpu_clusters: Vec<CpuClusterConfig>,
    #[serde(default)]
    pub devfreq_entities: Vec<DevfreqEntityConfig>,
}

fn default_version() -> u32 {
    1
}

fn default_device() -> String {
    "mainline".to_string()
}

impl Default for PowerStatsConfig {
    fn default() -> Self {
        Self {
            version: 1,
            device: default_device(),
            qcom_stats: Some(QcomStatsConfig {
                sysfs_dir: "/sys/devices/platform/soc@0/c3f0000.sram".to_string(),
                tick_rate_hz: default_qtimer_hz(),
            }),
            cpu_clusters: vec![
                CpuClusterConfig { name: "CPU-Little".to_string(), cpu_index: 0 },
                CpuClusterConfig { name: "CPU-Big".to_string(), cpu_index: 4 },
                CpuClusterConfig { name: "CPU-Prime".to_string(), cpu_index: 7 },
            ],
            devfreq_entities: vec![DevfreqEntityConfig {
                name: "GPU".to_string(),
                sysfs_dir: "/sys/class/devfreq/3d00000.gpu".to_string(),
            }],
        }
    }
}

impl PowerStatsConfig {
    pub fn load_or_default(path: &Path) -> Self {
        match fs::read_to_string(path) {
            Ok(raw) => match serde_json::from_str::<PowerStatsConfig>(&raw) {
                Ok(cfg) => {
                    info!(
                        "Loaded power stats config v{} for '{}' from {}",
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
                    "Power stats config {} not readable ({}) — using built-in mainline defaults",
                    path.display(),
                    err
                );
                Self::default()
            }
        }
    }
}
