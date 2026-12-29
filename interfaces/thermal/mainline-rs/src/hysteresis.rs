// SPDX-FileCopyrightText: The LineageOS Project
// SPDX-License-Identifier: Apache-2.0

//! Hot and cold thermal throttling severity evaluation with hysteresis.

use android_hardware_thermal::aidl::android::hardware::thermal::ThrottlingSeverity::ThrottlingSeverity;

/// Number of `ThrottlingSeverity` levels: NONE(0)..=SHUTDOWN(6).
pub const SEVERITY_COUNT: usize = 7;

pub const fn nan_thresholds() -> [f32; SEVERITY_COUNT] {
    [f32::NAN; SEVERITY_COUNT]
}

pub fn severity_to_index(sev: ThrottlingSeverity) -> usize {
    match sev {
        ThrottlingSeverity::NONE => 0,
        ThrottlingSeverity::LIGHT => 1,
        ThrottlingSeverity::MODERATE => 2,
        ThrottlingSeverity::SEVERE => 3,
        ThrottlingSeverity::CRITICAL => 4,
        ThrottlingSeverity::EMERGENCY => 5,
        ThrottlingSeverity::SHUTDOWN => 6,
        _ => 0,
    }
}

pub fn index_to_severity(idx: usize) -> ThrottlingSeverity {
    match idx {
        0 => ThrottlingSeverity::NONE,
        1 => ThrottlingSeverity::LIGHT,
        2 => ThrottlingSeverity::MODERATE,
        3 => ThrottlingSeverity::SEVERE,
        4 => ThrottlingSeverity::CRITICAL,
        5 => ThrottlingSeverity::EMERGENCY,
        6 => ThrottlingSeverity::SHUTDOWN,
        _ => ThrottlingSeverity::NONE,
    }
}

/// Computes the new `ThrottlingSeverity` from `temp_c`, checking both hot (`>= threshold`)
/// and cold (`<= threshold`) limits with `hysteresis_c` band against `prev`.
pub fn compute_severity(
    temp_c: f32,
    hot: &[f32; SEVERITY_COUNT],
    cold: &[f32; SEVERITY_COUNT],
    hysteresis_c: f32,
    prev: ThrottlingSeverity,
) -> ThrottlingSeverity {
    if !temp_c.is_finite() {
        return ThrottlingSeverity::NONE;
    }
    let hyst = hysteresis_c.max(0.0);
    let prev_idx = severity_to_index(prev);

    let mut hot_idx = 0usize;
    for i in (1..SEVERITY_COUNT).rev() {
        let thresh = hot[i];
        if !thresh.is_finite() {
            continue;
        }
        let effective = if i <= prev_idx { thresh - hyst } else { thresh };
        if temp_c >= effective {
            hot_idx = i;
            break;
        }
    }

    let mut cold_idx = 0usize;
    for i in (1..SEVERITY_COUNT).rev() {
        let thresh = cold[i];
        if !thresh.is_finite() {
            continue;
        }
        let effective = if i <= prev_idx { thresh + hyst } else { thresh };
        if temp_c <= effective {
            cold_idx = i;
            break;
        }
    }

    index_to_severity(hot_idx.max(cold_idx))
}

/// Returns `true` if `temp_c` is within `margin_c` of the lowest configured hot threshold.
pub fn is_near_hot_threshold(
    temp_c: f32,
    hot: &[f32; SEVERITY_COUNT],
    margin_c: f32,
) -> bool {
    if !temp_c.is_finite() {
        return false;
    }
    for &thresh in &hot[1..] {
        if thresh.is_finite() {
            return temp_c >= (thresh - margin_c);
        }
    }
    false
}
