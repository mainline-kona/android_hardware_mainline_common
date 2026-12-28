// SPDX-FileCopyrightText: The LineageOS Project
// SPDX-License-Identifier: Apache-2.0

use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::Duration;

use android_hardware_vibrator::aidl::android::hardware::vibrator::{
    Braking::Braking,
    CompositeEffect::CompositeEffect,
    CompositePrimitive::CompositePrimitive,
    CompositePwleV2::CompositePwleV2,
    Effect::Effect,
    EffectStrength::EffectStrength,
    FrequencyAccelerationMapEntry::FrequencyAccelerationMapEntry,
    IVibrator::{
        IVibrator, CAP_AMPLITUDE_CONTROL, CAP_COMPOSE_EFFECTS, CAP_GET_RESONANT_FREQUENCY,
        CAP_ON_CALLBACK, CAP_PERFORM_CALLBACK,
    },
    IVibratorCallback::IVibratorCallback,
    PrimitivePwle::PrimitivePwle,
    VendorEffect::VendorEffect,
};
use binder::{ExceptionCode, Interface, Result as BinderResult, Status, Strong};
use log::{error, warn};

use crate::ff::{InputFfDevice, LIGHT_MAGNITUDE, MEDIUM_MAGNITUDE, MIN_MAGNITUDE, STRONG_MAGNITUDE};
use crate::profiles;

const COMPOSE_DELAY_MAX_MS: i32 = 1000;
const COMPOSE_SIZE_MAX: i32 = 256;

struct CancelToken {
    gen: Mutex<u64>,
    cvar: Condvar,
}

impl CancelToken {
    fn new() -> Self {
        Self {
            gen: Mutex::new(0),
            cvar: Condvar::new(),
        }
    }

    fn cancel_and_next(&self) -> u64 {
        let mut g = self.gen.lock().unwrap();
        *g = g.wrapping_add(1);
        self.cvar.notify_all();
        *g
    }

    fn cancel_all(&self) {
        let mut g = self.gen.lock().unwrap();
        *g = g.wrapping_add(1);
        self.cvar.notify_all();
    }

    /// Sleeps for `dur` unless generation changes. Returns `true` if cancelled.
    fn sleep_interruptible(&self, my_gen: u64, dur: Duration) -> bool {
        if dur.is_zero() {
            return *self.gen.lock().unwrap() != my_gen;
        }
        let g = self.gen.lock().unwrap();
        let (g, _) = self
            .cvar
            .wait_timeout_while(g, dur, |curr| *curr == my_gen)
            .unwrap();
        *g != my_gen
    }
}

pub struct MainlineVibrator {
    ff: Arc<Mutex<InputFfDevice>>,
    cancel: Arc<CancelToken>,
}

impl MainlineVibrator {
    pub fn new(ff: InputFfDevice) -> Self {
        Self {
            ff: Arc::new(Mutex::new(ff)),
            cancel: Arc::new(CancelToken::new()),
        }
    }

    fn strength_to_magnitude(strength: EffectStrength) -> Result<u16, Status> {
        match strength {
            EffectStrength::LIGHT => Ok(LIGHT_MAGNITUDE),
            EffectStrength::MEDIUM => Ok(MEDIUM_MAGNITUDE),
            EffectStrength::STRONG => Ok(STRONG_MAGNITUDE),
            _ => Err(Status::new_exception(ExceptionCode::UNSUPPORTED_OPERATION, None)),
        }
    }

    fn scale_to_magnitude(scale: f32) -> u16 {
        let clamped = scale.clamp(0.0, 1.0);
        let curved = clamped.powf(0.85);
        (MIN_MAGNITUDE as f32 + curved * ((STRONG_MAGNITUDE - MIN_MAGNITUDE) as f32))
            .round() as u16
    }

    fn spawn_callback(&self, my_gen: u64, dur_ms: i32, callback: Option<&Strong<dyn IVibratorCallback>>) {
        let Some(cb) = callback.cloned() else {
            return;
        };
        let cancel = Arc::clone(&self.cancel);
        let dur = Duration::from_millis(dur_ms.max(0) as u64);
        thread::spawn(move || {
            if !cancel.sleep_interruptible(my_gen, dur) {
                if let Err(e) = cb.onComplete() {
                    warn!("onComplete callback failed: {e}");
                }
            }
        });
    }
}

impl Interface for MainlineVibrator {}

impl IVibrator for MainlineVibrator {
    fn getCapabilities(&self) -> BinderResult<i32> {
        let ff = self.ff.lock().unwrap();
        let mut caps = CAP_ON_CALLBACK | CAP_GET_RESONANT_FREQUENCY;
        if ff.support_gain {
            caps |= CAP_AMPLITUDE_CONTROL;
        }
        if ff.support_custom {
            caps |= CAP_PERFORM_CALLBACK | CAP_COMPOSE_EFFECTS;
        }
        Ok(caps)
    }

    fn off(&self) -> BinderResult<()> {
        self.cancel.cancel_all();
        let mut ff = self.ff.lock().unwrap();
        ff.off().map_err(|e| {
            error!("off() failed: errno={e}");
            Status::new_service_specific_error(e, None)
        })
    }

    fn on(
        &self,
        timeout_ms: i32,
        callback: Option<&Strong<dyn IVibratorCallback>>,
    ) -> BinderResult<()> {
        let my_gen = self.cancel.cancel_and_next();
        {
            let mut ff = self.ff.lock().unwrap();
            ff.play_constant(timeout_ms).map_err(|e| {
                error!("on({timeout_ms}ms) failed: errno={e}");
                Status::new_service_specific_error(e, None)
            })?;
        }
        self.spawn_callback(my_gen, timeout_ms, callback);
        Ok(())
    }

    fn perform(
        &self,
        effect: Effect,
        strength: EffectStrength,
        callback: Option<&Strong<dyn IVibratorCallback>>,
    ) -> BinderResult<i32> {
        let mag = Self::strength_to_magnitude(strength)?;
        let Some(stream) = profiles::get_effect_stream(effect.0 as u32) else {
            return Err(Status::new_exception(ExceptionCode::UNSUPPORTED_OPERATION, None));
        };
        let my_gen = self.cancel.cancel_and_next();
        let dur_ms = {
            let mut ff = self.ff.lock().unwrap();
            ff.play_stream(stream, mag).map_err(|e| {
                error!("perform({:?}) failed: errno={e}", effect);
                Status::new_service_specific_error(e, None)
            })?
        };
        self.spawn_callback(my_gen, dur_ms, callback);
        Ok(dur_ms)
    }

    fn getSupportedEffects(&self) -> BinderResult<Vec<Effect>> {
        let ff = self.ff.lock().unwrap();
        if !ff.support_custom {
            return Ok(Vec::new());
        }
        Ok(vec![
            Effect::CLICK,
            Effect::DOUBLE_CLICK,
            Effect::TICK,
            Effect::THUD,
            Effect::POP,
            Effect::HEAVY_CLICK,
            Effect::TEXTURE_TICK,
        ])
    }

    fn setAmplitude(&self, amplitude: f32) -> BinderResult<()> {
        if amplitude <= 0.0 || amplitude > 1.0 {
            return Err(Status::new_exception(ExceptionCode::ILLEGAL_ARGUMENT, None));
        }
        let mut ff = self.ff.lock().unwrap();
        if !ff.support_gain {
            return Err(Status::new_exception(ExceptionCode::UNSUPPORTED_OPERATION, None));
        }
        ff.set_amplitude(amplitude).map_err(|e| {
            error!("setAmplitude({amplitude}) failed: errno={e}");
            Status::new_service_specific_error(e, None)
        })
    }

    fn setExternalControl(&self, _enabled: bool) -> BinderResult<()> {
        Err(Status::new_exception(ExceptionCode::UNSUPPORTED_OPERATION, None))
    }

    fn getCompositionDelayMax(&self) -> BinderResult<i32> {
        Ok(COMPOSE_DELAY_MAX_MS)
    }

    fn getCompositionSizeMax(&self) -> BinderResult<i32> {
        Ok(COMPOSE_SIZE_MAX)
    }

    fn getSupportedPrimitives(&self) -> BinderResult<Vec<CompositePrimitive>> {
        let ff = self.ff.lock().unwrap();
        if !ff.support_custom {
            return Ok(Vec::new());
        }
        Ok(vec![
            CompositePrimitive::NOOP,
            CompositePrimitive::CLICK,
            CompositePrimitive::THUD,
            CompositePrimitive::SPIN,
            CompositePrimitive::QUICK_RISE,
            CompositePrimitive::SLOW_RISE,
            CompositePrimitive::QUICK_FALL,
            CompositePrimitive::LIGHT_TICK,
            CompositePrimitive::LOW_TICK,
        ])
    }

    fn getPrimitiveDuration(&self, primitive: CompositePrimitive) -> BinderResult<i32> {
        if primitive == CompositePrimitive::NOOP {
            return Ok(0);
        }
        match profiles::get_primitive_stream(primitive.0 as u32) {
            Some(stream) => Ok(stream.duration_ms()),
            None => Err(Status::new_exception(ExceptionCode::UNSUPPORTED_OPERATION, None)),
        }
    }

    fn compose(
        &self,
        composite: &[CompositeEffect],
        callback: Option<&Strong<dyn IVibratorCallback>>,
    ) -> BinderResult<()> {
        if composite.is_empty() || composite.len() as i32 > COMPOSE_SIZE_MAX {
            return Err(Status::new_exception(ExceptionCode::ILLEGAL_ARGUMENT, None));
        }

        // Validate all segments up front before cancelling or playing.
        for seg in composite {
            if seg.delayMs < 0 || seg.delayMs > COMPOSE_DELAY_MAX_MS {
                return Err(Status::new_exception(ExceptionCode::ILLEGAL_ARGUMENT, None));
            }
            if seg.scale < 0.0 || seg.scale > 1.0 {
                return Err(Status::new_exception(ExceptionCode::ILLEGAL_ARGUMENT, None));
            }
            if seg.primitive != CompositePrimitive::NOOP
                && profiles::get_primitive_stream(seg.primitive.0 as u32).is_none()
            {
                return Err(Status::new_exception(ExceptionCode::UNSUPPORTED_OPERATION, None));
            }
        }

        let my_gen = self.cancel.cancel_and_next();
        let segments: Vec<(i32, CompositePrimitive, f32)> = composite
            .iter()
            .map(|seg| (seg.delayMs, seg.primitive, seg.scale))
            .collect();
        let ff = Arc::clone(&self.ff);
        let cancel = Arc::clone(&self.cancel);
        let cb = callback.cloned();

        thread::spawn(move || {
            for (delay_ms, primitive, scale) in segments {
                if delay_ms > 0
                    && cancel.sleep_interruptible(my_gen, Duration::from_millis(delay_ms as u64))
                {
                    return;
                }
                if primitive == CompositePrimitive::NOOP || scale <= 0.005 {
                    continue;
                }
                let Some(stream) = profiles::get_primitive_stream(primitive.0 as u32) else {
                    continue;
                };
                let mag = Self::scale_to_magnitude(scale);
                let dur_ms = {
                    let mut dev = ff.lock().unwrap();
                    match dev.play_stream(stream, mag) {
                        Ok(d) => d,
                        Err(e) => {
                            error!("compose primitive {:?} failed: errno={e}", primitive);
                            return;
                        }
                    }
                };
                if cancel.sleep_interruptible(my_gen, Duration::from_millis(dur_ms.max(0) as u64)) {
                    let _ = ff.lock().unwrap().off();
                    return;
                }
            }
            if let Some(cb) = cb {
                if let Err(e) = cb.onComplete() {
                    warn!("compose onComplete callback failed: {e}");
                }
            }
        });

        Ok(())
    }

    fn getSupportedAlwaysOnEffects(&self) -> BinderResult<Vec<Effect>> {
        Err(Status::new_exception(ExceptionCode::UNSUPPORTED_OPERATION, None))
    }

    fn alwaysOnEnable(
        &self,
        _id: i32,
        _effect: Effect,
        _strength: EffectStrength,
    ) -> BinderResult<()> {
        Err(Status::new_exception(ExceptionCode::UNSUPPORTED_OPERATION, None))
    }

    fn alwaysOnDisable(&self, _id: i32) -> BinderResult<()> {
        Err(Status::new_exception(ExceptionCode::UNSUPPORTED_OPERATION, None))
    }

    fn getResonantFrequency(&self) -> BinderResult<f32> {
        Ok(self.ff.lock().unwrap().resonant_freq_hz)
    }

    fn getQFactor(&self) -> BinderResult<f32> {
        Err(Status::new_exception(ExceptionCode::UNSUPPORTED_OPERATION, None))
    }

    fn getFrequencyResolution(&self) -> BinderResult<f32> {
        Err(Status::new_exception(ExceptionCode::UNSUPPORTED_OPERATION, None))
    }

    fn getFrequencyMinimum(&self) -> BinderResult<f32> {
        Err(Status::new_exception(ExceptionCode::UNSUPPORTED_OPERATION, None))
    }

    fn getBandwidthAmplitudeMap(&self) -> BinderResult<Vec<f32>> {
        Err(Status::new_exception(ExceptionCode::UNSUPPORTED_OPERATION, None))
    }

    fn getPwlePrimitiveDurationMax(&self) -> BinderResult<i32> {
        Err(Status::new_exception(ExceptionCode::UNSUPPORTED_OPERATION, None))
    }

    fn getPwleCompositionSizeMax(&self) -> BinderResult<i32> {
        Err(Status::new_exception(ExceptionCode::UNSUPPORTED_OPERATION, None))
    }

    fn getSupportedBraking(&self) -> BinderResult<Vec<Braking>> {
        Err(Status::new_exception(ExceptionCode::UNSUPPORTED_OPERATION, None))
    }

    fn composePwle(
        &self,
        _composite: &[PrimitivePwle],
        _callback: Option<&Strong<dyn IVibratorCallback>>,
    ) -> BinderResult<()> {
        Err(Status::new_exception(ExceptionCode::UNSUPPORTED_OPERATION, None))
    }

    fn performVendorEffect(
        &self,
        _vendor_effect: &VendorEffect,
        _callback: Option<&Strong<dyn IVibratorCallback>>,
    ) -> BinderResult<()> {
        Err(Status::new_exception(ExceptionCode::UNSUPPORTED_OPERATION, None))
    }

    fn getFrequencyToOutputAccelerationMap(&self) -> BinderResult<Vec<FrequencyAccelerationMapEntry>> {
        Err(Status::new_exception(ExceptionCode::UNSUPPORTED_OPERATION, None))
    }

    fn getPwleV2PrimitiveDurationMaxMillis(&self) -> BinderResult<i32> {
        Err(Status::new_exception(ExceptionCode::UNSUPPORTED_OPERATION, None))
    }

    fn getPwleV2CompositionSizeMax(&self) -> BinderResult<i32> {
        Err(Status::new_exception(ExceptionCode::UNSUPPORTED_OPERATION, None))
    }

    fn getPwleV2PrimitiveDurationMinMillis(&self) -> BinderResult<i32> {
        Err(Status::new_exception(ExceptionCode::UNSUPPORTED_OPERATION, None))
    }

    fn composePwleV2(
        &self,
        _composite: &CompositePwleV2,
        _callback: Option<&Strong<dyn IVibratorCallback>>,
    ) -> BinderResult<()> {
        Err(Status::new_exception(ExceptionCode::UNSUPPORTED_OPERATION, None))
    }
}
