// SPDX-FileCopyrightText: The LineageOS Project
// SPDX-License-Identifier: Apache-2.0

//! Core library for the OnePlus 8T (`kebab_mainline`) Rust AIDL V3 Thermal HAL.

pub mod config;
pub mod forecast;
pub mod hysteresis;
pub mod monitor;
pub mod netlink;
pub mod service;
pub mod sysfs;
pub mod virtual_sensor;

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::PathBuf;
    use std::time::{Duration, Instant};

    use android_hardware_thermal::aidl::android::hardware::thermal::{
        CoolingType::CoolingType,
        TemperatureType::TemperatureType,
        ThrottlingSeverity::ThrottlingSeverity,
    };

    use crate::config::{hot_thresholds, ThermalConfig, VirtualSkinConfig};
    use crate::forecast::SkinForecaster;
    use crate::hysteresis::{compute_severity, nan_thresholds};
    use crate::netlink::{
        parse_thermal_nl_packet, ThermalNetlinkEvent, THERMAL_GENL_ATTR_CDEV_CUR_STATE,
        THERMAL_GENL_ATTR_CDEV_ID, THERMAL_GENL_ATTR_TZ_ID, THERMAL_GENL_ATTR_TZ_TEMP,
        THERMAL_GENL_ATTR_TZ_TRIP_ID, THERMAL_GENL_EVENT_CDEV_STATE_UPDATE,
        THERMAL_GENL_EVENT_TZ_TRIP_UP,
    };
    use crate::sysfs::{parse_sysfs_index, scan_cooling_devices, scan_thermal_zones};
    use crate::virtual_sensor::VirtualSkinSensor;

    fn make_temp_dir(tag: &str) -> PathBuf {
        let mut p = std::env::temp_dir();
        p.push(format!("thermal_kebab_test_{}_{}", tag, std::process::id()));
        let _ = fs::remove_dir_all(&p);
        fs::create_dir_all(&p).unwrap();
        p
    }

    #[test]
    fn hysteresis_hot_rising_and_falling() {
        let hot = hot_thresholds(39.0, 43.0, 46.0, 48.0, 52.0, 60.0);
        let cold = nan_thresholds();

        // Rising
        assert_eq!(compute_severity(38.9, &hot, &cold, 1.5, ThrottlingSeverity::NONE), ThrottlingSeverity::NONE);
        assert_eq!(compute_severity(39.0, &hot, &cold, 1.5, ThrottlingSeverity::NONE), ThrottlingSeverity::LIGHT);
        assert_eq!(compute_severity(43.5, &hot, &cold, 1.5, ThrottlingSeverity::LIGHT), ThrottlingSeverity::MODERATE);

        // Falling inside hysteresis band (43.0 - 1.5 = 41.5) stays MODERATE
        assert_eq!(compute_severity(42.0, &hot, &cold, 1.5, ThrottlingSeverity::MODERATE), ThrottlingSeverity::MODERATE);
        // Drops below 41.5 -> LIGHT
        assert_eq!(compute_severity(41.4, &hot, &cold, 1.5, ThrottlingSeverity::MODERATE), ThrottlingSeverity::LIGHT);
        // Drops below 37.5 -> NONE
        assert_eq!(compute_severity(37.4, &hot, &cold, 1.5, ThrottlingSeverity::LIGHT), ThrottlingSeverity::NONE);
    }

    #[test]
    fn hysteresis_cold_battery_protection() {
        let hot = hot_thresholds(40.0, 43.0, 45.0, 48.0, 52.0, 60.0);
        let cold = hot_thresholds(10.0, 5.0, 0.0, -5.0, -15.0, -20.0);

        assert_eq!(compute_severity(25.0, &hot, &cold, 1.0, ThrottlingSeverity::NONE), ThrottlingSeverity::NONE);
        assert_eq!(compute_severity(9.5, &hot, &cold, 1.0, ThrottlingSeverity::NONE), ThrottlingSeverity::LIGHT);
        assert_eq!(compute_severity(-0.5, &hot, &cold, 1.0, ThrottlingSeverity::LIGHT), ThrottlingSeverity::SEVERE);
        // Warming back to 0.5 stays SEVERE (0.0 + 1.0 = 1.0)
        assert_eq!(compute_severity(0.5, &hot, &cold, 1.0, ThrottlingSeverity::SEVERE), ThrottlingSeverity::SEVERE);
        // Warming to 1.1 drops to MODERATE (<= 5.0 + 1.0)
        assert_eq!(compute_severity(1.1, &hot, &cold, 1.0, ThrottlingSeverity::SEVERE), ThrottlingSeverity::MODERATE);
    }

    #[test]
    fn forecaster_steady_heating_cooling_and_clamp() {
        let cfg = ThermalConfig::default().forecast;
        let mut f = SkinForecaster::new(cfg);
        let t0 = Instant::now();

        // Heating at +0.10 C/s over 30 seconds (35.0 -> 38.0 C)
        for sec in 0..=30 {
            f.record(t0 + Duration::from_secs(sec), 35.0 + 0.10 * (sec as f32));
        }
        assert!((f.forecast(0).unwrap() - 38.0).abs() < 0.01);
        let pred_10 = f.forecast(10).unwrap();
        let pred_60 = f.forecast(60).unwrap();
        assert!(pred_10 > 38.8 && pred_10 < 39.1, "pred_10={pred_10}");
        // RC damping ensures 60s prediction is strictly less than linear 38 + 6 = 44
        assert!(pred_60 > 41.5 && pred_60 < 43.5, "pred_60={pred_60}");

        // Sub-5s window must return 0.0 slope (no false spike from startup ADC jitter)
        let mut short = SkinForecaster::new(ThermalConfig::default().forecast);
        short.record(t0, 35.0);
        short.record(t0 + Duration::from_millis(200), 35.2);
        assert_eq!(short.slope_c_per_s(), 0.0);

        // Huge unphysical spike over >=5s must be clamped to max_slope_c_per_s (0.35 C/s)
        let mut spike = SkinForecaster::new(ThermalConfig::default().forecast);
        spike.record(t0, 35.0);
        spike.record(t0 + Duration::from_secs(6), 50.0);
        assert!((spike.slope_c_per_s() - 0.35).abs() < 1e-4);
    }

    #[test]
    fn mock_sysfs_discovery_and_virtual_skin() {
        let root = make_temp_dir("sysfs");
        let zones = [
            (27, "skin-thermal", "40000"),
            (26, "skin-pm8150-thermal", "36000"),
            (29, "skin-msm-thermal", "42000"),
            (25, "bq28z610-0", "35000"),
            (34, "conn-thermal", "41000"),
        ];
        for (idx, ztype, temp) in zones {
            let zdir = root.join(format!("thermal_zone{idx}"));
            fs::create_dir_all(&zdir).unwrap();
            fs::write(zdir.join("type"), format!("{ztype}\n")).unwrap();
            fs::write(zdir.join("temp"), format!("{temp}\n")).unwrap();
        }
        let cdir = root.join("cooling_device3");
        fs::create_dir_all(&cdir).unwrap();
        fs::write(cdir.join("type"), "mp2650-chg\n").unwrap();
        fs::write(cdir.join("cur_state"), "2\n").unwrap();
        fs::write(cdir.join("max_state"), "5\n").unwrap();

        let cfg = ThermalConfig::default();
        let sensors = scan_thermal_zones(&root, &cfg);
        assert_eq!(sensors.len(), 5);
        // Sorted by numeric zone_index
        assert_eq!(sensors[0].zone_index, 25);
        assert_eq!(sensors[0].sensor_type, TemperatureType::BATTERY);
        assert_eq!(sensors[4].zone_index, 34);
        assert_eq!(sensors[4].sensor_type, TemperatureType::USB_PORT);

        let mut vskin =
            VirtualSkinSensor::from_config(&VirtualSkinConfig::default(), &sensors).unwrap();
        let t = vskin.evaluate(&sensors);
        // Weighted blend = 0.55*40 + 0.25*36 + 0.20*42 = 22 + 9 + 8.4 = 39.4,
        // clamped up by skin-thermal = 40.0 C -> LIGHT (>= 38.0).
        assert!((t.value - 40.0).abs() < 0.01, "val={}", t.value);
        assert_eq!(t.throttlingStatus, ThrottlingSeverity::LIGHT);

        let cdevs = scan_cooling_devices(&root);
        assert_eq!(cdevs.len(), 1);
        assert_eq!(cdevs[0].cdev_type, CoolingType::BATTERY);
        assert_eq!(cdevs[0].last_state, 2);
        assert_eq!(cdevs[0].max_state, 5);

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn genetlink_packet_parser() {
        fn build_nla_i32(attr_type: u16, val: i32) -> [u8; 8] {
            let mut b = [0u8; 8];
            b[0..2].copy_from_slice(&8u16.to_ne_bytes());
            b[2..4].copy_from_slice(&attr_type.to_ne_bytes());
            b[4..8].copy_from_slice(&val.to_ne_bytes());
            b
        }

        let family_id: u16 = 42;
        let mut msg = Vec::new();
        // Message 1: TZ_TRIP_UP on tz_id=27, trip=0, temp=48500
        let attrs1 = [
            build_nla_i32(THERMAL_GENL_ATTR_TZ_ID, 27),
            build_nla_i32(THERMAL_GENL_ATTR_TZ_TRIP_ID, 0),
            build_nla_i32(THERMAL_GENL_ATTR_TZ_TEMP, 48500),
        ];
        let len1 = (20 + attrs1.len() * 8) as u32;
        msg.extend_from_slice(&len1.to_ne_bytes());
        msg.extend_from_slice(&family_id.to_ne_bytes());
        msg.extend_from_slice(&0u16.to_ne_bytes());
        msg.extend_from_slice(&0u32.to_ne_bytes());
        msg.extend_from_slice(&0u32.to_ne_bytes());
        msg.push(THERMAL_GENL_EVENT_TZ_TRIP_UP);
        msg.push(1);
        msg.extend_from_slice(&0u16.to_ne_bytes());
        for a in attrs1 {
            msg.extend_from_slice(&a);
        }

        // Message 2: CDEV_STATE_UPDATE on cdev_id=3, cur_state=2
        let attrs2 = [
            build_nla_i32(THERMAL_GENL_ATTR_CDEV_ID, 3),
            build_nla_i32(THERMAL_GENL_ATTR_CDEV_CUR_STATE, 2),
        ];
        let len2 = (20 + attrs2.len() * 8) as u32;
        msg.extend_from_slice(&len2.to_ne_bytes());
        msg.extend_from_slice(&family_id.to_ne_bytes());
        msg.extend_from_slice(&0u16.to_ne_bytes());
        msg.extend_from_slice(&0u32.to_ne_bytes());
        msg.extend_from_slice(&0u32.to_ne_bytes());
        msg.push(THERMAL_GENL_EVENT_CDEV_STATE_UPDATE);
        msg.push(1);
        msg.extend_from_slice(&0u16.to_ne_bytes());
        for a in attrs2 {
            msg.extend_from_slice(&a);
        }

        let parsed = parse_thermal_nl_packet(&msg, family_id);
        assert_eq!(
            parsed,
            vec![
                ThermalNetlinkEvent::TripUp {
                    tz_id: 27,
                    trip_id: Some(0),
                    temp_mc: Some(48500),
                },
                ThermalNetlinkEvent::CdevStateUpdate {
                    cdev_id: 3,
                    cur_state: Some(2),
                },
            ]
        );
    }

    #[test]
    fn parse_sysfs_index_validation() {
        assert_eq!(parse_sysfs_index("thermal_zone0", "thermal_zone"), Some(0));
        assert_eq!(parse_sysfs_index("thermal_zone35", "thermal_zone"), Some(35));
        assert_eq!(parse_sysfs_index("thermal_zone", "thermal_zone"), None);
        assert_eq!(parse_sysfs_index("thermal_zone1a", "thermal_zone"), None);
    }
}
