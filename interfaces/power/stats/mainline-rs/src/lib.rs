// SPDX-FileCopyrightText: The LineageOS Project
// SPDX-License-Identifier: Apache-2.0

//! Core library for the Mainline Rust AIDL V2 PowerStats HAL.

pub mod config;
pub mod providers;
pub mod service;

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::PathBuf;

    use android_hardware_power_stats::aidl::android::hardware::power::stats::IPowerStats::IPowerStats;
    use binder::ExceptionCode;

    use crate::config::{CpuClusterConfig, DevfreqEntityConfig, PowerStatsConfig, QcomStatsConfig};
    use crate::providers::{parse_devfreq_trans_stat, parse_qcom_sleep_stats, ticks_to_ms};
    use crate::service::PowerStatsService;

    fn make_temp_dir(tag: &str) -> PathBuf {
        let mut p = std::env::temp_dir();
        p.push(format!("power_stats_mainline_test_{}_{}", tag, std::process::id()));
        let _ = fs::remove_dir_all(&p);
        fs::create_dir_all(&p).unwrap();
        p
    }

    #[test]
    fn qcom_ticks_to_ms_conversion() {
        // 19.2 MHz QTimer: 19,200 ticks = 1 ms; 19,200,000 ticks = 1000 ms
        assert_eq!(ticks_to_ms(19_200, 19_200_000), 1);
        assert_eq!(ticks_to_ms(19_200_000 * 3600, 19_200_000), 3_600_000);
        assert_eq!(ticks_to_ms(100, 0), 0);
    }

    #[test]
    fn parse_qcom_sleep_stats_lines() {
        let sample = "\
aosd count=42 last_entered=19200000 last_exited=38400000 accumulated=192000000
cxsd count=100 last_entered=50000000 last_exited=60000000 accumulated=384000000
";
        let recs = parse_qcom_sleep_stats(sample);
        assert_eq!(recs.len(), 2);
        assert_eq!(recs[0].name, "aosd");
        assert_eq!(recs[0].count, 42);
        assert_eq!(recs[0].accumulated, 192_000_000);
        assert_eq!(recs[1].name, "cxsd");
        assert_eq!(recs[1].count, 100);
    }

    #[test]
    fn parse_devfreq_trans_stat_table() {
        let sample = "\
     From  :   To
           : 150000000 330000000 670000000   time(ms)
* 150000000:         0        10        20   125000
  330000000:        15         0         5    50000
  670000000:        25         8         0   200000
Total transition : 83
";
        let opps = parse_devfreq_trans_stat(sample);
        assert_eq!(opps.len(), 3);
        assert_eq!(opps[0].freq_hz, 150_000_000);
        assert_eq!(opps[0].time_ms, 125_000);
        assert_eq!(opps[0].transitions_in, 40); // 0 + 15 + 25
        assert_eq!(opps[2].freq_hz, 670_000_000);
        assert_eq!(opps[2].time_ms, 200_000);
        assert_eq!(opps[2].transitions_in, 25); // 20 + 5 + 0
    }

    #[test]
    fn service_discovery_and_vts_contracts() {
        let root = make_temp_dir("service");
        let qcom_dir = root.join("qcom_stats");
        let cpu_root = root.join("cpu");
        let gpu_dir = root.join("gpu");
        fs::create_dir_all(&qcom_dir).unwrap();
        fs::create_dir_all(cpu_root.join("cpu0/cpuidle/state0")).unwrap();
        fs::create_dir_all(cpu_root.join("cpu0/cpuidle/state1")).unwrap();
        fs::create_dir_all(&gpu_dir).unwrap();

        fs::write(
            qcom_dir.join("system_sleep_stats"),
            "aosd count=10 last_entered=19200000 last_exited=38400000 accumulated=192000000\n\
             cxsd count=20 last_entered=19200000 last_exited=38400000 accumulated=384000000\n",
        )
        .unwrap();
        fs::write(
            qcom_dir.join("subsystem_sleep_stats"),
            "modem count=5 last_entered=19200000 last_exited=38400000 accumulated=96000000\n\
             adsp count=8 last_entered=19200000 last_exited=38400000 accumulated=192000000\n",
        )
        .unwrap();

        fs::write(cpu_root.join("cpu0/cpuidle/state0/name"), "WFI\n").unwrap();
        fs::write(cpu_root.join("cpu0/cpuidle/state0/time"), "5000000\n").unwrap();
        fs::write(cpu_root.join("cpu0/cpuidle/state0/usage"), "100\n").unwrap();
        fs::write(cpu_root.join("cpu0/cpuidle/state1/name"), "cpu-sleep-0-0\n").unwrap();
        fs::write(cpu_root.join("cpu0/cpuidle/state1/time"), "25000000\n").unwrap();
        fs::write(cpu_root.join("cpu0/cpuidle/state1/usage"), "50\n").unwrap();

        fs::write(
            gpu_dir.join("trans_stat"),
            "     From  :   To\n\
                       : 150000000 670000000   time(ms)\n\
             * 150000000:         0        12   10000\n\
               670000000:        12         0    5000\n",
        )
        .unwrap();

        let cfg = PowerStatsConfig {
            version: 1,
            device: "test".to_string(),
            qcom_stats: Some(QcomStatsConfig {
                sysfs_dir: qcom_dir.to_string_lossy().into_owned(),
                tick_rate_hz: 19_200_000,
            }),
            cpu_clusters: vec![CpuClusterConfig {
                name: "CPU-Little".to_string(),
                cpu_index: 0,
            }],
            devfreq_entities: vec![DevfreqEntityConfig {
                name: "GPU".to_string(),
                sysfs_dir: gpu_dir.to_string_lossy().into_owned(),
            }],
        };

        let svc = PowerStatsService::new_with_config(cfg, &cpu_root);
        let entities = svc.getPowerEntityInfo().unwrap();
        // SoC + MPSS + ADSP + CPU-Little + GPU = 5
        assert_eq!(entities.len(), 5);
        assert_eq!(entities[0].name, "SoC");
        assert_eq!(entities[1].name, "MPSS");
        assert_eq!(entities[2].name, "ADSP");
        assert_eq!(entities[3].name, "CPU-Little");
        assert_eq!(entities[4].name, "GPU");

        // Empty slice returns all 5
        let all = svc.getStateResidency(&[]).unwrap();
        assert_eq!(all.len(), 5);
        assert_eq!(all[0].stateResidencyData[0].totalTimeInStateMs, 10_000);
        assert_eq!(all[0].stateResidencyData[0].totalStateEntryCount, 10);
        assert_eq!(all[3].stateResidencyData[1].totalTimeInStateMs, 25_000);
        assert_eq!(all[4].stateResidencyData[0].totalTimeInStateMs, 10_000);

        // VTS contract: invalid IDs must return EX_ILLEGAL_ARGUMENT
        let err = svc.getStateResidency(&[999]).unwrap_err();
        assert_eq!(err.exception_code(), ExceptionCode::ILLEGAL_ARGUMENT);
        let err = svc.getEnergyConsumed(&[0]).unwrap_err();
        assert_eq!(err.exception_code(), ExceptionCode::ILLEGAL_ARGUMENT);
        let err = svc.readEnergyMeter(&[0]).unwrap_err();
        assert_eq!(err.exception_code(), ExceptionCode::ILLEGAL_ARGUMENT);

        let _ = fs::remove_dir_all(&root);
    }
}
