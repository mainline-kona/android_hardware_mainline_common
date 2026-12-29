// SPDX-FileCopyrightText: The LineageOS Project
// SPDX-License-Identifier: Apache-2.0

//! Skin temperature forecaster (`0..60 s`) for Android ADPF / `forecastSkinTemperature`.
//!
//! Uses an exponentially-weighted linear slope over a sliding 120 s window, clamped to
//! physical thermal slew limits, and damped with a first-order RC envelope (`tau = 90 s`)
//! so long-horizon predictions don't linearly overshoot.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

use crate::config::ForecastConfig;

#[derive(Debug, Clone, Copy)]
struct Sample {
    t: Instant,
    temp_c: f32,
}

#[derive(Debug)]
pub struct SkinForecaster {
    cfg: ForecastConfig,
    samples: VecDeque<Sample>,
}

impl SkinForecaster {
    pub fn new(cfg: ForecastConfig) -> Self {
        Self {
            cfg,
            samples: VecDeque::with_capacity(128),
        }
    }

    pub fn max_seconds(&self) -> i32 {
        self.cfg.max_seconds
    }

    pub fn sample_count(&self) -> usize {
        self.samples.len()
    }

    /// Record a new finite skin temperature sample at monotonic time `now`.
    pub fn record(&mut self, now: Instant, temp_c: f32) {
        if !temp_c.is_finite() {
            return;
        }
        // Avoid duplicate timestamps with 0 dt.
        if let Some(last) = self.samples.back_mut() {
            if now <= last.t {
                last.temp_c = temp_c;
                return;
            }
        }
        self.samples.push_back(Sample { t: now, temp_c });

        let window = Duration::from_secs(self.cfg.window_seconds.max(10));
        while let Some(front) = self.samples.front() {
            if now.saturating_duration_since(front.t) > window && self.samples.len() > 2 {
                self.samples.pop_front();
            } else {
                break;
            }
        }
    }

    /// Estimates the current exponentially-weighted temperature rate of change (`°C / s`),
    /// clamped to physical thermal slew limits.
    pub fn slope_c_per_s(&self) -> f32 {
        if self.samples.len() < 2 {
            return 0.0;
        }
        let oldest = self.samples.front().unwrap().t;
        let newest = self.samples.back().unwrap().t;
        // Require at least 5 seconds of history before estimating a trend so sub-second
        // ADC quantization noise right after startup cannot produce a bogus slope.
        if newest.saturating_duration_since(oldest) < Duration::from_secs(5) {
            return 0.0;
        }
        let half_life_s = (self.cfg.window_seconds as f64 / 4.0).max(10.0);
        let decay = std::f64::consts::LN_2 / half_life_s;

        // Weighted linear regression over relative time x = -(newest - t) in seconds.
        let mut sw = 0.0f64;
        let mut swx = 0.0f64;
        let mut swy = 0.0f64;
        let mut swxx = 0.0f64;
        let mut swxy = 0.0f64;

        for s in &self.samples {
            let age_s = newest.saturating_duration_since(s.t).as_secs_f64();
            let x = -age_s;
            let y = s.temp_c as f64;
            let w = (-decay * age_s).exp();

            sw += w;
            swx += w * x;
            swy += w * y;
            swxx += w * x * x;
            swxy += w * x * y;
        }

        let denom = sw * swxx - swx * swx;
        if denom.abs() < 1e-9 {
            return 0.0;
        }
        let raw_slope = ((sw * swxy - swx * swy) / denom) as f32;
        if !raw_slope.is_finite() {
            return 0.0;
        }
        raw_slope.clamp(self.cfg.min_slope_c_per_s, self.cfg.max_slope_c_per_s)
    }

    /// Forecast skin temperature `forecast_seconds` into the future.
    ///
    /// Returns `None` if no valid skin sample has been recorded yet.
    pub fn forecast(&self, forecast_seconds: i32) -> Option<f32> {
        let current = self.samples.back()?.temp_c;
        if !current.is_finite() {
            return None;
        }
        if forecast_seconds == 0 {
            return Some(current);
        }

        let slope = self.slope_c_per_s();
        let dt = forecast_seconds as f32;
        let tau = self.cfg.rc_tau_seconds.max(1.0);
        // First-order RC damping: delta = slope * tau * (1 - exp(-dt / tau)).
        // For small dt (<< tau), this reduces to slope * dt; for dt = 60s, it gently tapers.
        let effective_dt = tau * (1.0 - (-dt / tau).exp());
        let predicted = current + slope * effective_dt;
        predicted.is_finite().then_some(predicted)
    }
}
