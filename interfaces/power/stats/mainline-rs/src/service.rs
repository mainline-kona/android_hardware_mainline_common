// SPDX-FileCopyrightText: The LineageOS Project
// SPDX-License-Identifier: Apache-2.0

//! `android.hardware.power.stats.IPowerStats` AIDL V2 Binder service implementation.

use std::collections::HashSet;
use std::ffi::CStr;
use std::io::Write;
use std::path::Path;

use android_hardware_power_stats::aidl::android::hardware::power::stats::{
    Channel::Channel,
    EnergyConsumer::EnergyConsumer,
    EnergyConsumerResult::EnergyConsumerResult,
    EnergyMeasurement::EnergyMeasurement,
    IPowerStats::IPowerStats,
    PowerEntity::PowerEntity,
    State::State,
    StateResidencyResult::StateResidencyResult,
};
use binder::{ExceptionCode, Interface, Status, StatusCode};
use log::info;

use crate::config::{PowerStatsConfig, DEFAULT_CONFIG_PATH};
use crate::providers::{discover_entities, ManagedEntity};

pub const DEFAULT_CPU_SYSFS_ROOT: &str = "/sys/devices/system/cpu";

pub struct PowerStatsService {
    device_name: String,
    entities: Vec<ManagedEntity>,
    valid_entity_ids: HashSet<i32>,
}

impl PowerStatsService {
    pub fn new_default() -> Self {
        let config = PowerStatsConfig::load_or_default(Path::new(DEFAULT_CONFIG_PATH));
        Self::new_with_config(config, Path::new(DEFAULT_CPU_SYSFS_ROOT))
    }

    pub fn new_with_config(config: PowerStatsConfig, cpu_sysfs_root: &Path) -> Self {
        let entities = discover_entities(&config, cpu_sysfs_root);
        let valid_entity_ids: HashSet<i32> = entities.iter().map(|e| e.id).collect();
        info!(
            "Initialized Mainline Rust PowerStats V2 HAL for '{}': {} power entities",
            config.device,
            entities.len()
        );
        Self {
            device_name: config.device,
            entities,
            valid_entity_ids,
        }
    }
}

fn format_duration_ms(ms: i64) -> String {
    if ms < 0 {
        return format!("{ms}ms");
    }
    let total_secs = ms / 1000;
    let rem_ms = ms % 1000;
    let hours = total_secs / 3600;
    let mins = (total_secs % 3600) / 60;
    let secs = total_secs % 60;
    if hours > 0 {
        format!("{hours}h {mins:02}m {secs:02}s")
    } else if mins > 0 {
        format!("{mins}m {secs:02}.{rem_ms:03}s")
    } else {
        format!("{secs}.{rem_ms:03}s")
    }
}

impl Interface for PowerStatsService {
    fn dump(&self, writer: &mut dyn Write, _args: &[&CStr]) -> Result<(), StatusCode> {
        let _ = writeln!(writer, "=== Mainline Rust PowerStats HAL (V2) ===");
        let _ = writeln!(
            writer,
            "Device: {} | Entities: {} | EnergyConsumers: 0 | EnergyMeters: 0",
            self.device_name,
            self.entities.len()
        );

        for ent in &self.entities {
            let _ = writeln!(writer, "\nEntity [{}] {}:", ent.id, ent.name);
            match ent.read_residency() {
                Some(res_list) => {
                    for res in res_list {
                        let sname = ent
                            .states
                            .iter()
                            .find(|s| s.id == res.id)
                            .map(|s| s.name.as_str())
                            .unwrap_or("?");
                        let _ = writeln!(
                            writer,
                            "  [{:02}] {:16} time={:>12} ms ({:>12})  count={:<10} last_entry={} ms",
                            res.id,
                            sname,
                            res.totalTimeInStateMs,
                            format_duration_ms(res.totalTimeInStateMs),
                            res.totalStateEntryCount,
                            res.lastEntryTimestampMs
                        );
                    }
                }
                None => {
                    let _ = writeln!(writer, "  <unavailable>");
                }
            }
        }
        Ok(())
    }
}

impl IPowerStats for PowerStatsService {
    fn getPowerEntityInfo(&self) -> binder::Result<Vec<PowerEntity>> {
        Ok(self
            .entities
            .iter()
            .map(|e| PowerEntity {
                id: e.id,
                name: e.name.clone(),
                states: e
                    .states
                    .iter()
                    .map(|s| State { id: s.id, name: s.name.clone() })
                    .collect(),
            })
            .collect())
    }

    fn getStateResidency(
        &self,
        power_entity_ids: &[i32],
    ) -> binder::Result<Vec<StateResidencyResult>> {
        for &id in power_entity_ids {
            if !self.valid_entity_ids.contains(&id) {
                return Err(Status::new_exception_str(
                    ExceptionCode::ILLEGAL_ARGUMENT,
                    Some("Invalid powerEntityId"),
                ));
            }
        }

        let target_ids: Vec<i32> = if power_entity_ids.is_empty() {
            self.entities.iter().map(|e| e.id).collect()
        } else {
            power_entity_ids.to_vec()
        };

        let mut results = Vec::with_capacity(target_ids.len());
        for id in target_ids {
            if let Some(ent) = self.entities.iter().find(|e| e.id == id) {
                if let Some(data) = ent.read_residency() {
                    results.push(StateResidencyResult {
                        id: ent.id,
                        stateResidencyData: data,
                    });
                }
            }
        }
        Ok(results)
    }

    fn getEnergyConsumerInfo(&self) -> binder::Result<Vec<EnergyConsumer>> {
        Ok(Vec::new())
    }

    fn getEnergyConsumed(
        &self,
        energy_consumer_ids: &[i32],
    ) -> binder::Result<Vec<EnergyConsumerResult>> {
        if !energy_consumer_ids.is_empty() {
            return Err(Status::new_exception_str(
                ExceptionCode::ILLEGAL_ARGUMENT,
                Some("Invalid energyConsumerId"),
            ));
        }
        Ok(Vec::new())
    }

    fn getEnergyMeterInfo(&self) -> binder::Result<Vec<Channel>> {
        Ok(Vec::new())
    }

    fn readEnergyMeter(&self, channel_ids: &[i32]) -> binder::Result<Vec<EnergyMeasurement>> {
        if !channel_ids.is_empty() {
            return Err(Status::new_exception_str(
                ExceptionCode::ILLEGAL_ARGUMENT,
                Some("Invalid channelId"),
            ));
        }
        Ok(Vec::new())
    }
}
