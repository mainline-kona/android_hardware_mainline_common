// SPDX-FileCopyrightText: The LineageOS Project
// SPDX-License-Identifier: Apache-2.0

mod oos8t;

#[derive(Clone, Copy)]
pub struct EffectStream {
    pub effect_id: u32,
    pub play_rate_hz: u32,
    pub data: &'static [i8],
}

impl EffectStream {
    pub fn duration_ms(&self) -> i32 {
        if self.play_rate_hz == 0 {
            return 0;
        }
        (((self.data.len() as u64) * 1000) / (self.play_rate_hz as u64)) as i32 + 1
    }
}

pub fn get_effect_stream(effect_id: u32) -> Option<&'static EffectStream> {
    oos8t::EFFECTS_OOS8T
        .iter()
        .find(|e| e.effect_id == effect_id)
}

pub fn get_primitive_stream(primitive_id: u32) -> Option<&'static EffectStream> {
    oos8t::PRIMITIVES_OOS8T
        .iter()
        .find(|e| e.effect_id == primitive_id)
}
