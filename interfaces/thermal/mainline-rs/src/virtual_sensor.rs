// SPDX-FileCopyrightText: The LineageOS Project
// SPDX-License-Identifier: Apache-2.0

//! Composite `VIRTUAL-SKIN` sensor blending multiple PCB skin thermistors.

use android_hardware_thermal::aidl::android::hardware::thermal::{
    Temperature::Temperature,
    TemperatureThreshold::TemperatureThreshold,
    TemperatureType::TemperatureType,
    ThrottlingSeverity::ThrottlingSeverity,
};

use crate::config::{opt_array_to_f32, VirtualSkinConfig};
use crate::hysteresis::{compute_severity, SEVERITY_COUNT};
use crate::sysfs::PhysicalSensor;

#[derive(Debug, Clone)]
pub struct VirtualSkinSensor {
    pub name: String,
    pub hot_thresholds: [f32; SEVERITY_COUNT],
    pub cold_thresholds: [f32; SEVERITY_COUNT],
    pub hysteresis_c: f32,
    pub clamp_min_sensor_idx: Option<usize>,
    /// Pairs of `(physical_sensor_index, weight)`.
    pub components: Vec<(usize, f32)>,
    pub last_temp_c: f32,
    pub last_severity: ThrottlingSeverity,
}

impl VirtualSkinSensor {
    /// Builds a `VirtualSkinSensor` if at least one configured component sensor exists.
    pub fn from_config(cfg: &VirtualSkinConfig, sensors: &[PhysicalSensor]) -> Option<Self> {
        let mut components = Vec::new();
        for comp in &cfg.components {
            if comp.weight <= 0.0 || !comp.weight.is_finite() {
                continue;
            }
            if let Some(idx) = sensors.iter().position(|s| s.name == comp.sensor) {
                components.push((idx, comp.weight));
            }
        }
        if components.is_empty() {
            return None;
        }
        let clamp_min_sensor_idx = cfg
            .clamp_min_sensor
            .as_deref()
            .and_then(|name| sensors.iter().position(|s| s.name == name));

        let mut v = Self {
            name: cfg.name.clone(),
            hot_thresholds: opt_array_to_f32(&cfg.hot_thresholds),
            cold_thresholds: opt_array_to_f32(&cfg.cold_thresholds),
            hysteresis_c: cfg.hysteresis_c.max(0.0),
            clamp_min_sensor_idx,
            components,
            last_temp_c: f32::NAN,
            last_severity: ThrottlingSeverity::NONE,
        };
        let _ = v.evaluate(sensors);
        Some(v)
    }

    /// Evaluates the composite skin temperature from the latest readings in `sensors`.
    pub fn evaluate(&mut self, sensors: &[PhysicalSensor]) -> Temperature {
        let mut weighted_sum = 0.0f32;
        let mut weight_total = 0.0f32;

        for &(idx, weight) in &self.components {
            if let Some(s) = sensors.get(idx) {
                if s.last_temp_c.is_finite() {
                    weighted_sum += s.last_temp_c * weight;
                    weight_total += weight;
                }
            }
        }

        let mut temp_c = if weight_total > 0.0 {
            weighted_sum / weight_total
        } else {
            f32::NAN
        };

        // Safety floor: never report cooler than the primary skin thermistor (e.g. skin-thermal)
        // so localized charger heat is never masked by cooler PCB regions.
        if let Some(clamp_idx) = self.clamp_min_sensor_idx {
            if let Some(s) = sensors.get(clamp_idx) {
                if s.last_temp_c.is_finite() && (!temp_c.is_finite() || s.last_temp_c > temp_c) {
                    temp_c = s.last_temp_c;
                }
            }
        }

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
            r#type: TemperatureType::SKIN,
            name: self.name.clone(),
            value: temp_c,
            throttlingStatus: sev,
        }
    }

    pub fn to_threshold(&self) -> TemperatureThreshold {
        TemperatureThreshold {
            r#type: TemperatureType::SKIN,
            name: self.name.clone(),
            hotThrottlingThresholds: self.hot_thresholds.to_vec(),
            coldThrottlingThresholds: self.cold_thresholds.to_vec(),
        }
    }
}
