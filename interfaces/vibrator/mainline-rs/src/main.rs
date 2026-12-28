// SPDX-FileCopyrightText: The LineageOS Project
// SPDX-License-Identifier: Apache-2.0

mod ff;
mod profiles;
mod vibrator;

use android_hardware_vibrator::aidl::android::hardware::vibrator::IVibrator::BnVibrator;
use binder::BinderFeatures;
use log::info;

use crate::ff::InputFfDevice;
use crate::vibrator::MainlineVibrator;

fn main() {
    android_logger::init_once(
        android_logger::Config::default()
            .with_tag("vibrator-mainline-rs")
            .with_max_level(log::LevelFilter::Info),
    );

    binder::ProcessState::start_thread_pool();

    let ff_dev = InputFfDevice::open();
    let service = MainlineVibrator::new(ff_dev);
    let binder = BnVibrator::new_binder(service, BinderFeatures::default());

    let service_name = "android.hardware.vibrator.IVibrator/default";
    binder::add_service(service_name, binder.as_binder())
        .expect("Failed to register android.hardware.vibrator.IVibrator/default");

    info!("Registered {service_name} (AIDL V4 Rust EV_FF 24 kHz RTP HAL)");
    binder::ProcessState::join_thread_pool();
}
