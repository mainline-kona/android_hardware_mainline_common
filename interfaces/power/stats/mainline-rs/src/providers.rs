// SPDX-FileCopyrightText: The LineageOS Project
// SPDX-License-Identifier: Apache-2.0

//! Pluggable sysfs state-residency providers for `IPowerStats` V2.

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};

use android_hardware_power_stats::aidl::android::hardware::power::stats::{
    State::State,
    StateResidency::StateResidency,
};

use crate::config::{CpuClusterConfig, DevfreqEntityConfig, PowerStatsConfig};

/// Parsed line from `qcom_stats` sysfs (`system_sleep_stats` or `subsystem_sleep_stats`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QcomSleepRecord {
    pub name: String,
    pub count: u64,
    pub last_entered: u64,
    pub last_exited: u64,
    pub accumulated: u64,
}

/// Converts QTimer ticks (typically 19.2 MHz) to milliseconds using 128-bit arithmetic.
pub fn ticks_to_ms(ticks: u64, tick_rate_hz: u64) -> i64 {
    if tick_rate_hz == 0 {
        return 0;
    }
    let ms = (ticks as u128 * 1000u128) / (tick_rate_hz as u128);
    ms.min(i64::MAX as u128) as i64
}

/// Parses lines of the form:
/// `aosd count=123 last_entered=456 last_exited=789 accumulated=101112`
pub fn parse_qcom_sleep_stats(text: &str) -> Vec<QcomSleepRecord> {
    let mut out = Vec::new();
    for line in text.lines() {
        let mut parts = line.split_whitespace();
        let Some(name) = parts.next() else {
            continue;
        };
        let mut count = 0u64;
        let mut last_entered = 0u64;
        let mut last_exited = 0u64;
        let mut accumulated = 0u64;
        let mut valid = false;

        for kv in parts {
            if let Some((k, v)) = kv.split_once('=') {
                if let Ok(num) = v.parse::<u64>() {
                    match k {
                        "count" => {
                            count = num;
                            valid = true;
                        }
                        "last_entered" => last_entered = num,
                        "last_exited" => last_exited = num,
                        "accumulated" => accumulated = num,
                        _ => {}
                    }
                }
            }
        }
        if valid {
            out.push(QcomSleepRecord {
                name: name.to_string(),
                count,
                last_entered,
                last_exited,
                accumulated,
            });
        }
    }
    out
}

/// Parsed OPP row from Linux `/sys/class/devfreq/<dev>/trans_stat`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DevfreqOppStat {
    pub freq_hz: u64,
    pub transitions_in: i64,
    pub time_ms: i64,
}

/// Parses Linux `devfreq` `trans_stat` table into per-OPP residency & incoming transition counts.
pub fn parse_devfreq_trans_stat(text: &str) -> Vec<DevfreqOppStat> {
    let mut freqs: Vec<u64> = Vec::new();
    let mut time_ms_by_row: Vec<i64> = Vec::new();
    let mut incoming_by_col: Vec<i64> = Vec::new();

    for raw_line in text.lines() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with("From") || line.starts_with("Total") {
            continue;
        }
        // Header line with target frequencies: ": 150000000 205000000 ... time(ms)"
        if let Some(rest) = line.strip_prefix(':') {
            freqs = rest
                .split_whitespace()
                .filter_map(|tok| tok.parse::<u64>().ok())
                .collect();
            incoming_by_col = vec![0i64; freqs.len()];
            time_ms_by_row = vec![0i64; freqs.len()];
            continue;
        }

        if freqs.is_empty() {
            continue;
        }

        // Data row: "* 150000000: 0 160 5 ... 1252088" or "205000000: 206 0 ..."
        let clean = line.trim_start_matches('*').trim();
        let Some((lhs, rhs)) = clean.split_once(':') else {
            continue;
        };
        let Ok(row_freq) = lhs.trim().parse::<u64>() else {
            continue;
        };
        let Some(row_idx) = freqs.iter().position(|&f| f == row_freq) else {
            continue;
        };
        let nums: Vec<i64> = rhs
            .split_whitespace()
            .filter_map(|tok| tok.parse::<i64>().ok())
            .collect();
        if nums.len() >= freqs.len() + 1 {
            for (col, &cnt) in nums[..freqs.len()].iter().enumerate() {
                incoming_by_col[col] = incoming_by_col[col].saturating_add(cnt);
            }
            time_ms_by_row[row_idx] = nums[freqs.len()];
        }
    }

    freqs
        .into_iter()
        .enumerate()
        .map(|(i, freq_hz)| DevfreqOppStat {
            freq_hz,
            transitions_in: incoming_by_col[i],
            time_ms: time_ms_by_row[i],
        })
        .collect()
}

pub enum EntityBackend {
    /// SoC-level `system_sleep_stats` (`AOSD`, `CXSD`, `DDR`).
    QcomSoc {
        path: PathBuf,
        tick_rate_hz: u64,
        /// `(state_id, raw_record_name)`
        states: Vec<(i32, String)>,
    },
    /// Subsystem-level `subsystem_sleep_stats` (`modem`, `adsp`, `cdsp`, ...).
    QcomSubsystem {
        path: PathBuf,
        tick_rate_hz: u64,
        raw_name: String,
    },
    /// Generic Linux `cpuidle` directory for one representative CPU.
    CpuIdle {
        /// `(state_id, state_dir_path)`
        state_dirs: Vec<(i32, PathBuf)>,
    },
    /// Generic Linux `devfreq` `trans_stat` file.
    Devfreq {
        trans_stat_path: PathBuf,
        /// `(state_id, freq_hz)`
        opps: Vec<(i32, u64)>,
    },
}

pub struct ManagedEntity {
    pub id: i32,
    pub name: String,
    pub states: Vec<State>,
    pub backend: EntityBackend,
}

impl ManagedEntity {
    pub fn read_residency(&self) -> Option<Vec<StateResidency>> {
        match &self.backend {
            EntityBackend::QcomSoc { path, tick_rate_hz, states } => {
                let text = fs::read_to_string(path).ok()?;
                let map: HashMap<String, QcomSleepRecord> = parse_qcom_sleep_stats(&text)
                    .into_iter()
                    .map(|r| (r.name.clone(), r))
                    .collect();
                let mut out = Vec::with_capacity(states.len());
                for (state_id, raw_name) in states {
                    if let Some(rec) = map.get(raw_name) {
                        out.push(StateResidency {
                            id: *state_id,
                            totalTimeInStateMs: ticks_to_ms(rec.accumulated, *tick_rate_hz),
                            totalStateEntryCount: rec.count.min(i64::MAX as u64) as i64,
                            lastEntryTimestampMs: ticks_to_ms(rec.last_entered, *tick_rate_hz),
                        });
                    }
                }
                Some(out)
            }
            EntityBackend::QcomSubsystem { path, tick_rate_hz, raw_name } => {
                let text = fs::read_to_string(path).ok()?;
                let rec = parse_qcom_sleep_stats(&text)
                    .into_iter()
                    .find(|r| r.name == *raw_name)?;
                Some(vec![StateResidency {
                    id: 0,
                    totalTimeInStateMs: ticks_to_ms(rec.accumulated, *tick_rate_hz),
                    totalStateEntryCount: rec.count.min(i64::MAX as u64) as i64,
                    lastEntryTimestampMs: ticks_to_ms(rec.last_entered, *tick_rate_hz),
                }])
            }
            EntityBackend::CpuIdle { state_dirs } => {
                let mut out = Vec::with_capacity(state_dirs.len());
                for (state_id, dir) in state_dirs {
                    let time_us = read_u64(&dir.join("time")).unwrap_or(0);
                    let usage = read_u64(&dir.join("usage")).unwrap_or(0);
                    out.push(StateResidency {
                        id: *state_id,
                        totalTimeInStateMs: (time_us / 1000).min(i64::MAX as u64) as i64,
                        totalStateEntryCount: usage.min(i64::MAX as u64) as i64,
                        lastEntryTimestampMs: 0,
                    });
                }
                Some(out)
            }
            EntityBackend::Devfreq { trans_stat_path, opps } => {
                let text = fs::read_to_string(trans_stat_path).ok()?;
                let map: HashMap<u64, DevfreqOppStat> = parse_devfreq_trans_stat(&text)
                    .into_iter()
                    .map(|r| (r.freq_hz, r))
                    .collect();
                let mut out = Vec::with_capacity(opps.len());
                for (state_id, freq_hz) in opps {
                    if let Some(stat) = map.get(freq_hz) {
                        out.push(StateResidency {
                            id: *state_id,
                            totalTimeInStateMs: stat.time_ms,
                            totalStateEntryCount: stat.transitions_in,
                            lastEntryTimestampMs: 0,
                        });
                    }
                }
                Some(out)
            }
        }
    }
}

fn read_u64(path: &Path) -> Option<u64> {
    fs::read_to_string(path).ok()?.trim().parse().ok()
}

fn read_trimmed(path: &Path) -> Option<String> {
    let s = fs::read_to_string(path).ok()?;
    let t = s.trim();
    (!t.is_empty()).then(|| t.to_string())
}

fn normalize_subsystem_name(raw: &str) -> String {
    match raw {
        "modem" => "MPSS".to_string(),
        other => other.to_ascii_uppercase(),
    }
}

fn format_freq_name(freq_hz: u64) -> String {
    if freq_hz >= 1_000_000 {
        format!("{}MHz", freq_hz / 1_000_000)
    } else if freq_hz >= 1_000 {
        format!("{}kHz", freq_hz / 1_000)
    } else {
        format!("{}Hz", freq_hz)
    }
}

/// Discovers all available `PowerEntity` backends from `config` under `cpu_sysfs_root`.
pub fn discover_entities(config: &PowerStatsConfig, cpu_sysfs_root: &Path) -> Vec<ManagedEntity> {
    let mut entities = Vec::new();
    let mut next_id = 0i32;

    // 1. Qualcomm qcom_stats (SoC sleep modes + SMEM subsystems)
    if let Some(ref qcfg) = config.qcom_stats {
        let base = Path::new(&qcfg.sysfs_dir);
        let sys_path = base.join("system_sleep_stats");
        if let Ok(text) = fs::read_to_string(&sys_path) {
            let recs = parse_qcom_sleep_stats(&text);
            if !recs.is_empty() {
                let mut states = Vec::with_capacity(recs.len());
                let mut raw_states = Vec::with_capacity(recs.len());
                for (i, rec) in recs.into_iter().enumerate() {
                    let sid = i as i32;
                    states.push(State { id: sid, name: rec.name.to_ascii_uppercase() });
                    raw_states.push((sid, rec.name));
                }
                entities.push(ManagedEntity {
                    id: next_id,
                    name: "SoC".to_string(),
                    states,
                    backend: EntityBackend::QcomSoc {
                        path: sys_path,
                        tick_rate_hz: qcfg.tick_rate_hz,
                        states: raw_states,
                    },
                });
                next_id += 1;
            }
        }

        let sub_path = base.join("subsystem_sleep_stats");
        if let Ok(text) = fs::read_to_string(&sub_path) {
            for rec in parse_qcom_sleep_stats(&text) {
                entities.push(ManagedEntity {
                    id: next_id,
                    name: normalize_subsystem_name(&rec.name),
                    states: vec![State { id: 0, name: "SLEEP".to_string() }],
                    backend: EntityBackend::QcomSubsystem {
                        path: sub_path.clone(),
                        tick_rate_hz: qcfg.tick_rate_hz,
                        raw_name: rec.name,
                    },
                });
                next_id += 1;
            }
        }
    }

    // 2. Generic Linux cpuidle per CPU cluster
    for cluster in &config.cpu_clusters {
        if let Some(ent) = discover_cpuidle_entity(next_id, cluster, cpu_sysfs_root) {
            entities.push(ent);
            next_id += 1;
        }
    }

    // 3. Generic Linux devfreq trans_stat (e.g., GPU OPPs)
    for df in &config.devfreq_entities {
        if let Some(ent) = discover_devfreq_entity(next_id, df) {
            entities.push(ent);
            next_id += 1;
        }
    }

    entities
}

fn discover_cpuidle_entity(
    id: i32,
    cluster: &CpuClusterConfig,
    cpu_sysfs_root: &Path,
) -> Option<ManagedEntity> {
    let cpuidle_dir = cpu_sysfs_root
        .join(format!("cpu{}", cluster.cpu_index))
        .join("cpuidle");
    let entries = fs::read_dir(&cpuidle_dir).ok()?;

    let mut dirs: Vec<(i32, PathBuf)> = entries
        .flatten()
        .filter_map(|e| {
            let fname = e.file_name();
            let s = fname.to_string_lossy();
            let idx: i32 = s.strip_prefix("state")?.parse().ok()?;
            Some((idx, e.path()))
        })
        .collect();
    dirs.sort_by_key(|(idx, _)| *idx);
    if dirs.is_empty() {
        return None;
    }

    let mut states = Vec::with_capacity(dirs.len());
    let mut state_dirs = Vec::with_capacity(dirs.len());
    for (i, (_, path)) in dirs.into_iter().enumerate() {
        let sid = i as i32;
        let name = read_trimmed(&path.join("name")).unwrap_or_else(|| format!("state{sid}"));
        states.push(State { id: sid, name });
        state_dirs.push((sid, path));
    }

    Some(ManagedEntity {
        id,
        name: cluster.name.clone(),
        states,
        backend: EntityBackend::CpuIdle { state_dirs },
    })
}

fn discover_devfreq_entity(id: i32, cfg: &DevfreqEntityConfig) -> Option<ManagedEntity> {
    let trans_stat_path = Path::new(&cfg.sysfs_dir).join("trans_stat");
    let text = fs::read_to_string(&trans_stat_path).ok()?;
    let stats = parse_devfreq_trans_stat(&text);
    if stats.is_empty() {
        return None;
    }

    let mut states = Vec::with_capacity(stats.len());
    let mut opps = Vec::with_capacity(stats.len());
    for (i, opp) in stats.into_iter().enumerate() {
        let sid = i as i32;
        states.push(State { id: sid, name: format_freq_name(opp.freq_hz) });
        opps.push((sid, opp.freq_hz));
    }

    Some(ManagedEntity {
        id,
        name: cfg.name.clone(),
        states,
        backend: EntityBackend::Devfreq { trans_stat_path, opps },
    })
}
