// SPDX-FileCopyrightText: The LineageOS Project
// SPDX-License-Identifier: Apache-2.0

//! `android.hardware.thermal.IThermal` AIDL V3 Binder service implementation.

use std::ffi::CStr;
use std::io::Write;
use std::path::Path;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::time::Instant;

use android_hardware_thermal::aidl::android::hardware::thermal::{
    CoolingDevice::CoolingDevice,
    CoolingType::CoolingType,
    ICoolingDeviceChangedCallback::ICoolingDeviceChangedCallback,
    IThermal::IThermal,
    IThermalChangedCallback::IThermalChangedCallback,
    Temperature::Temperature,
    TemperatureThreshold::TemperatureThreshold,
    TemperatureType::TemperatureType,
};
use binder::{DeathRecipient, ExceptionCode, IBinder, Interface, SpIBinder, Status, Strong};
use log::{info, warn};

use crate::config::{ThermalConfig, DEFAULT_CONFIG_PATH};
use crate::forecast::SkinForecaster;
use crate::hysteresis::{is_near_hot_threshold, severity_to_index};
use crate::monitor::{MonitorStats, ThermalMonitor};
use crate::netlink::ThermalNetlinkEvent;
use crate::sysfs::{
    scan_cooling_devices, scan_thermal_zones, CoolingEntry, PhysicalSensor,
    DEFAULT_THERMAL_SYSFS_DIR,
};
use crate::virtual_sensor::VirtualSkinSensor;

struct ThermalCallbackEntry {
    callback: Strong<dyn IThermalChangedCallback>,
    filter: Option<TemperatureType>,
    _death_recipient: DeathRecipient,
}

struct CoolingCallbackEntry {
    callback: Strong<dyn ICoolingDeviceChangedCallback>,
    filter: CoolingType,
    _death_recipient: DeathRecipient,
}

pub struct ThermalState {
    pub config: ThermalConfig,
    pub sensors: Vec<PhysicalSensor>,
    pub virtual_skin: Option<VirtualSkinSensor>,
    pub cooling_devices: Vec<CoolingEntry>,
    pub forecaster: SkinForecaster,
}

impl ThermalState {
    pub fn new(sysfs_root: &Path, config: ThermalConfig) -> Self {
        let sensors = scan_thermal_zones(sysfs_root, &config);
        let virtual_skin = config
            .virtual_skin
            .as_ref()
            .and_then(|vcfg| VirtualSkinSensor::from_config(vcfg, &sensors));
        let cooling_devices = scan_cooling_devices(sysfs_root);
        let mut forecaster = SkinForecaster::new(config.forecast.clone());

        let initial_skin = Self::current_skin_temp(&sensors, &virtual_skin);
        if initial_skin.is_finite() {
            forecaster.record(Instant::now(), initial_skin);
        }

        info!(
            "Initialized Mainline Rust Thermal V3 HAL: {} physical sensors, virtual_skin={}, {} cooling devices",
            sensors.len(),
            virtual_skin.is_some(),
            cooling_devices.len()
        );

        Self {
            config,
            sensors,
            virtual_skin,
            cooling_devices,
            forecaster,
        }
    }

    fn current_skin_temp(
        sensors: &[PhysicalSensor],
        virtual_skin: &Option<VirtualSkinSensor>,
    ) -> f32 {
        if let Some(vs) = virtual_skin {
            if vs.last_temp_c.is_finite() {
                return vs.last_temp_c;
            }
        }
        sensors
            .iter()
            .find(|s| s.sensor_type == TemperatureType::SKIN && s.last_temp_c.is_finite())
            .map(|s| s.last_temp_c)
            .unwrap_or(f32::NAN)
    }

    /// Reads all sensors (or targeted ones from netlink events), updates `VIRTUAL-SKIN` and
    /// `SkinForecaster`, and returns `(changed_temps, changed_cdevs, next_interval_ms)`.
    pub fn poll_and_diff(
        &mut self,
        nl_events: &[ThermalNetlinkEvent],
        has_callbacks: bool,
    ) -> (Vec<Temperature>, Vec<CoolingDevice>, u64) {
        let mut changed_temps = Vec::new();
        let mut changed_cdevs = Vec::new();

        // If woken exclusively by targeted netlink events, still re-read all sensors cheaply
        // only when needed, or targeted zones + skin components.
        let full_scan = nl_events.is_empty();
        let mut skin_dirty = false;

        if full_scan {
            for s in &mut self.sensors {
                let prev = s.last_severity;
                let cur = s.read_temperature();
                if cur.throttlingStatus != prev {
                    changed_temps.push(cur);
                }
            }
            skin_dirty = true;
            for c in &mut self.cooling_devices {
                let prev = c.last_state;
                let cur = c.read_cooling();
                if cur.value != prev {
                    changed_cdevs.push(cur);
                }
            }
        } else {
            for ev in nl_events {
                match *ev {
                    ThermalNetlinkEvent::TripUp { tz_id, .. }
                    | ThermalNetlinkEvent::TripDown { tz_id, .. }
                    | ThermalNetlinkEvent::GovernorChange { tz_id } => {
                        if let Some(s) = self.sensors.iter_mut().find(|s| s.zone_index == tz_id) {
                            let prev = s.last_severity;
                            let cur = s.read_temperature();
                            if s.sensor_type == TemperatureType::SKIN {
                                skin_dirty = true;
                            }
                            if cur.throttlingStatus != prev {
                                changed_temps.push(cur);
                            }
                        }
                    }
                    ThermalNetlinkEvent::CdevStateUpdate { cdev_id, .. } => {
                        if let Some(c) = self
                            .cooling_devices
                            .iter_mut()
                            .find(|c| c.cdev_index == cdev_id)
                        {
                            let prev = c.last_state;
                            let cur = c.read_cooling();
                            if cur.value != prev {
                                changed_cdevs.push(cur);
                            }
                        }
                    }
                    ThermalNetlinkEvent::Other { .. } => {}
                }
            }
        }

        if skin_dirty {
            if let Some(ref mut vs) = self.virtual_skin {
                let prev = vs.last_severity;
                let cur = vs.evaluate(&self.sensors);
                if cur.throttlingStatus != prev {
                    changed_temps.push(cur);
                }
            }
            let skin_c = Self::current_skin_temp(&self.sensors, &self.virtual_skin);
            if skin_c.is_finite() {
                self.forecaster.record(Instant::now(), skin_c);
            }
        }

        let next_interval_ms = self.compute_next_interval_ms(has_callbacks);
        (changed_temps, changed_cdevs, next_interval_ms)
    }

    fn compute_next_interval_ms(&self, has_callbacks: bool) -> u64 {
        let mon = &self.config.monitor;
        let mut max_sev = 0usize;
        let mut any_warm = false;

        for s in &self.sensors {
            let sev = severity_to_index(s.last_severity);
            max_sev = max_sev.max(sev);
            if sev == 0 && is_near_hot_threshold(s.last_temp_c, &s.hot_thresholds, mon.warm_margin_c)
            {
                any_warm = true;
            }
        }
        if let Some(ref vs) = self.virtual_skin {
            let sev = severity_to_index(vs.last_severity);
            max_sev = max_sev.max(sev);
            if sev == 0
                && is_near_hot_threshold(vs.last_temp_c, &vs.hot_thresholds, mon.warm_margin_c)
            {
                any_warm = true;
            }
        }

        if max_sev >= 2 {
            // MODERATE or higher: crisp 1 s tracking
            mon.throttling_interval_ms
        } else if max_sev == 1 || any_warm {
            // LIGHT or within warm_margin_c of LIGHT: 2 s tracking
            mon.warm_interval_ms
        } else if has_callbacks {
            // Cool & idle with listeners: slow 30 s heartbeat (genetlink wakes immediately on trips)
            mon.idle_interval_ms
        } else {
            // No callbacks registered: 30 s heartbeat just to keep skin forecaster fresh
            mon.idle_interval_ms
        }
    }
}

struct CallbackRegistry {
    thermal: Vec<ThermalCallbackEntry>,
    cooling: Vec<CoolingCallbackEntry>,
}

pub struct ThermalService {
    state: Arc<Mutex<ThermalState>>,
    callbacks: Arc<Mutex<CallbackRegistry>>,
    monitor: ThermalMonitor,
}

impl ThermalService {
    pub fn new_default() -> Self {
        let config = ThermalConfig::load_or_default(Path::new(DEFAULT_CONFIG_PATH));
        Self::new_with_paths(Path::new(DEFAULT_THERMAL_SYSFS_DIR), config)
    }

    pub fn new_with_paths(sysfs_root: &Path, config: ThermalConfig) -> Self {
        let state = Arc::new(Mutex::new(ThermalState::new(sysfs_root, config)));
        let callbacks = Arc::new(Mutex::new(CallbackRegistry {
            thermal: Vec::new(),
            cooling: Vec::new(),
        }));

        let state_bg = Arc::clone(&state);
        let cbs_bg = Arc::clone(&callbacks);

        let monitor = ThermalMonitor::start(move |nl_events| {
            let has_cbs = {
                let reg = cbs_bg.lock().unwrap();
                !reg.thermal.is_empty() || !reg.cooling.is_empty()
            };

            let (changed_temps, changed_cdevs, next_ms) = {
                let mut st = state_bg.lock().unwrap();
                st.poll_and_diff(nl_events, has_cbs)
            };

            if !changed_temps.is_empty() {
                dispatch_thermal_callbacks(&cbs_bg, &changed_temps);
            }
            if !changed_cdevs.is_empty() {
                dispatch_cooling_callbacks(&cbs_bg, &changed_cdevs);
            }
            next_ms
        });

        Self { state, callbacks, monitor }
    }

    fn monitor_stats(&self) -> &Arc<MonitorStats> {
        self.monitor.stats()
    }
}

fn dispatch_thermal_callbacks(
    registry: &Arc<Mutex<CallbackRegistry>>,
    temps: &[Temperature],
) {
    let snapshot: Vec<(Strong<dyn IThermalChangedCallback>, Option<TemperatureType>)> = {
        let reg = registry.lock().unwrap();
        reg.thermal
            .iter()
            .map(|e| (e.callback.clone(), e.filter))
            .collect()
    };

    let mut dead: Vec<SpIBinder> = Vec::new();
    for temp in temps {
        for (cb, filter) in &snapshot {
            if let Some(f) = filter {
                if *f != temp.r#type {
                    continue;
                }
            }
            if let Err(err) = cb.notifyThrottling(temp) {
                warn!("notifyThrottling failed for {}: {}", temp.name, err);
                if err.transaction_error() == binder::StatusCode::DEAD_OBJECT {
                    dead.push(cb.as_binder());
                }
            }
        }
    }

    if !dead.is_empty() {
        let mut reg = registry.lock().unwrap();
        reg.thermal.retain(|e| !dead.contains(&e.callback.as_binder()));
    }
}

fn dispatch_cooling_callbacks(
    registry: &Arc<Mutex<CallbackRegistry>>,
    cdevs: &[CoolingDevice],
) {
    let snapshot: Vec<(Strong<dyn ICoolingDeviceChangedCallback>, CoolingType)> = {
        let reg = registry.lock().unwrap();
        reg.cooling
            .iter()
            .map(|e| (e.callback.clone(), e.filter))
            .collect()
    };

    let mut dead: Vec<SpIBinder> = Vec::new();
    for cdev in cdevs {
        for (cb, filter) in &snapshot {
            if *filter != cdev.r#type {
                continue;
            }
            if let Err(err) = cb.notifyCoolingDeviceChanged(cdev) {
                warn!("notifyCoolingDeviceChanged failed for {}: {}", cdev.name, err);
                if err.transaction_error() == binder::StatusCode::DEAD_OBJECT {
                    dead.push(cb.as_binder());
                }
            }
        }
    }

    if !dead.is_empty() {
        let mut reg = registry.lock().unwrap();
        reg.cooling.retain(|e| !dead.contains(&e.callback.as_binder()));
    }
}

impl Interface for ThermalService {
    fn dump(&self, writer: &mut dyn Write, _args: &[&CStr]) -> Result<(), binder::StatusCode> {
        let st = self.state.lock().unwrap();
        let reg = self.callbacks.lock().unwrap();
        let stats = self.monitor_stats();

        let _ = writeln!(writer, "=== Mainline Rust Thermal HAL (V3) ===");
        let _ = writeln!(
            writer,
            "Device: {} | Netlink: {} (events={}) | Timer ticks: {} | Interval: {}ms",
            st.config.device,
            stats.netlink_connected.load(Ordering::Relaxed),
            stats.netlink_events.load(Ordering::Relaxed),
            stats.timer_ticks.load(Ordering::Relaxed),
            stats.current_interval_ms.load(Ordering::Relaxed),
        );
        let _ = writeln!(
            writer,
            "Callbacks: thermal={} cooling={}",
            reg.thermal.len(),
            reg.cooling.len()
        );

        let _ = writeln!(
            writer,
            "\nSkin Forecaster: samples={} slope={:+.4} C/s | 0s={:.2}C 10s={:.2}C 30s={:.2}C 60s={:.2}C",
            st.forecaster.sample_count(),
            st.forecaster.slope_c_per_s(),
            st.forecaster.forecast(0).unwrap_or(f32::NAN),
            st.forecaster.forecast(10).unwrap_or(f32::NAN),
            st.forecaster.forecast(30).unwrap_or(f32::NAN),
            st.forecaster.forecast(60).unwrap_or(f32::NAN),
        );

        if let Some(ref vs) = st.virtual_skin {
            let _ = writeln!(
                writer,
                "\nVirtual Sensor:\n  {:24} type={:?} temp={:.2}C sev={:?} hyst={:.1}C",
                vs.name,
                TemperatureType::SKIN,
                vs.last_temp_c,
                vs.last_severity,
                vs.hysteresis_c
            );
        }

        let _ = writeln!(writer, "\nPhysical Sensors ({}):", st.sensors.len());
        for s in &st.sensors {
            let _ = writeln!(
                writer,
                "  tz{:02} {:24} type={:?} temp={:.2}C sev={:?}",
                s.zone_index, s.name, s.sensor_type, s.last_temp_c, s.last_severity
            );
        }

        let _ = writeln!(writer, "\nCooling Devices ({}):", st.cooling_devices.len());
        for c in &st.cooling_devices {
            let _ = writeln!(
                writer,
                "  cdev{:02} {:24} type={:?} state={}/{}",
                c.cdev_index, c.name, c.cdev_type, c.last_state, c.max_state
            );
        }

        Ok(())
    }
}

impl IThermal for ThermalService {
    fn getCoolingDevices(&self) -> binder::Result<Vec<CoolingDevice>> {
        let mut st = self.state.lock().unwrap();
        Ok(st.cooling_devices.iter_mut().map(|c| c.read_cooling()).collect())
    }

    fn getCoolingDevicesWithType(
        &self,
        in_type: CoolingType,
    ) -> binder::Result<Vec<CoolingDevice>> {
        let mut st = self.state.lock().unwrap();
        Ok(st
            .cooling_devices
            .iter_mut()
            .filter(|c| c.cdev_type == in_type)
            .map(|c| c.read_cooling())
            .collect())
    }

    fn getTemperatures(&self) -> binder::Result<Vec<Temperature>> {
        let mut st = self.state.lock().unwrap();
        let mut out: Vec<Temperature> =
            st.sensors.iter_mut().map(|s| s.read_temperature()).collect();
        if let Some(mut vs) = st.virtual_skin.take() {
            let temp = vs.evaluate(&st.sensors);
            st.virtual_skin = Some(vs);
            out.push(temp);
        }
        Ok(out)
    }

    fn getTemperaturesWithType(
        &self,
        in_type: TemperatureType,
    ) -> binder::Result<Vec<Temperature>> {
        let mut st = self.state.lock().unwrap();
        let state = &mut *st;
        let mut out = Vec::new();
        for (i, s) in state.sensors.iter_mut().enumerate() {
            if s.sensor_type == in_type {
                out.push(s.read_temperature());
            } else if in_type == TemperatureType::SKIN {
                let is_comp = state
                    .virtual_skin
                    .as_ref()
                    .map(|vs| vs.components.iter().any(|&(idx, _)| idx == i))
                    .unwrap_or(false);
                if is_comp {
                    let _ = s.read_temperature();
                }
            }
        }
        if in_type == TemperatureType::SKIN {
            if let Some(ref mut vs) = state.virtual_skin {
                out.push(vs.evaluate(&state.sensors));
            }
        }
        Ok(out)
    }

    fn getTemperatureThresholds(&self) -> binder::Result<Vec<TemperatureThreshold>> {
        let st = self.state.lock().unwrap();
        let mut out: Vec<TemperatureThreshold> =
            st.sensors.iter().map(|s| s.to_threshold()).collect();
        if let Some(ref vs) = st.virtual_skin {
            out.push(vs.to_threshold());
        }
        Ok(out)
    }

    fn getTemperatureThresholdsWithType(
        &self,
        in_type: TemperatureType,
    ) -> binder::Result<Vec<TemperatureThreshold>> {
        let st = self.state.lock().unwrap();
        let mut out: Vec<TemperatureThreshold> = st
            .sensors
            .iter()
            .filter(|s| s.sensor_type == in_type)
            .map(|s| s.to_threshold())
            .collect();
        if in_type == TemperatureType::SKIN {
            if let Some(ref vs) = st.virtual_skin {
                out.push(vs.to_threshold());
            }
        }
        Ok(out)
    }

    fn registerThermalChangedCallback(
        &self,
        callback: &Strong<dyn IThermalChangedCallback>,
    ) -> binder::Result<()> {
        self.register_thermal_cb_inner(callback, None)
    }

    fn registerThermalChangedCallbackWithType(
        &self,
        callback: &Strong<dyn IThermalChangedCallback>,
        in_type: TemperatureType,
    ) -> binder::Result<()> {
        self.register_thermal_cb_inner(callback, Some(in_type))
    }

    fn unregisterThermalChangedCallback(
        &self,
        callback: &Strong<dyn IThermalChangedCallback>,
    ) -> binder::Result<()> {
        let target = callback.as_binder();
        let mut reg = self.callbacks.lock().unwrap();
        let before = reg.thermal.len();
        reg.thermal.retain(|e| e.callback.as_binder() != target);
        if reg.thermal.len() == before {
            return Err(Status::new_exception_str(
                ExceptionCode::ILLEGAL_ARGUMENT,
                Some("Callback wasn't registered"),
            ));
        }
        Ok(())
    }

    fn registerCoolingDeviceChangedCallbackWithType(
        &self,
        callback: &Strong<dyn ICoolingDeviceChangedCallback>,
        in_type: CoolingType,
    ) -> binder::Result<()> {
        let target = callback.as_binder();
        {
            let mut reg = self.callbacks.lock().unwrap();
            if reg.cooling.iter().any(|e| e.callback.as_binder() == target) {
                return Err(Status::new_exception_str(
                    ExceptionCode::ILLEGAL_ARGUMENT,
                    Some("Callback already registered"),
                ));
            }

            let cbs_weak = Arc::downgrade(&self.callbacks);
            let dead_binder = target.clone();
            let mut recipient = DeathRecipient::new(move || {
                if let Some(cbs) = cbs_weak.upgrade() {
                    let mut reg = cbs.lock().unwrap();
                    reg.cooling.retain(|e| e.callback.as_binder() != dead_binder);
                }
            });
            let _ = target.clone().link_to_death(&mut recipient);

            reg.cooling.push(CoolingCallbackEntry {
                callback: callback.clone(),
                filter: in_type,
                _death_recipient: recipient,
            });
        }
        self.monitor.wake();
        Ok(())
    }

    fn unregisterCoolingDeviceChangedCallback(
        &self,
        callback: &Strong<dyn ICoolingDeviceChangedCallback>,
    ) -> binder::Result<()> {
        let target = callback.as_binder();
        let mut reg = self.callbacks.lock().unwrap();
        let before = reg.cooling.len();
        reg.cooling.retain(|e| e.callback.as_binder() != target);
        if reg.cooling.len() == before {
            return Err(Status::new_exception_str(
                ExceptionCode::ILLEGAL_ARGUMENT,
                Some("Callback wasn't registered"),
            ));
        }
        Ok(())
    }

    fn forecastSkinTemperature(&self, forecast_seconds: i32) -> binder::Result<f32> {
        if forecast_seconds < 0 {
            return Err(Status::new_exception_str(
                ExceptionCode::ILLEGAL_ARGUMENT,
                Some("forecastSeconds must be non-negative"),
            ));
        }
        let mut st = self.state.lock().unwrap();
        if forecast_seconds > st.forecaster.max_seconds() {
            return Err(Status::new_exception_str(
                ExceptionCode::UNSUPPORTED_OPERATION,
                Some("forecastSeconds exceeds supported range"),
            ));
        }

        // Refresh SKIN sensors on demand so forecastSeconds==0 is always live.
        for s in &mut st.sensors {
            if s.sensor_type == TemperatureType::SKIN {
                let _ = s.read_temperature();
            }
        }
        if let Some(mut vs) = st.virtual_skin.take() {
            let _ = vs.evaluate(&st.sensors);
            st.virtual_skin = Some(vs);
        }
        let skin_c = ThermalState::current_skin_temp(&st.sensors, &st.virtual_skin);
        if skin_c.is_finite() {
            st.forecaster.record(Instant::now(), skin_c);
        }

        st.forecaster.forecast(forecast_seconds).ok_or_else(|| {
            Status::new_exception_str(
                ExceptionCode::UNSUPPORTED_OPERATION,
                Some("Skin temperature sample unavailable"),
            )
        })
    }
}

impl ThermalService {
    fn register_thermal_cb_inner(
        &self,
        callback: &Strong<dyn IThermalChangedCallback>,
        filter: Option<TemperatureType>,
    ) -> binder::Result<()> {
        let target = callback.as_binder();
        {
            let mut reg = self.callbacks.lock().unwrap();
            if reg.thermal.iter().any(|e| e.callback.as_binder() == target) {
                return Err(Status::new_exception_str(
                    ExceptionCode::ILLEGAL_ARGUMENT,
                    Some("Callback already registered"),
                ));
            }

            let cbs_weak = Arc::downgrade(&self.callbacks);
            let dead_binder = target.clone();
            let mut recipient = DeathRecipient::new(move || {
                if let Some(cbs) = cbs_weak.upgrade() {
                    let mut reg = cbs.lock().unwrap();
                    reg.thermal.retain(|e| e.callback.as_binder() != dead_binder);
                }
            });
            let _ = target.clone().link_to_death(&mut recipient);

            reg.thermal.push(ThermalCallbackEntry {
                callback: callback.clone(),
                filter,
                _death_recipient: recipient,
            });
        }
        self.monitor.wake();
        Ok(())
    }
}
