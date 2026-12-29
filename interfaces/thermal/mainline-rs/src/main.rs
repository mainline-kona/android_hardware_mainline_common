// SPDX-FileCopyrightText: The LineageOS Project
// SPDX-License-Identifier: Apache-2.0

use android_hardware_thermal::aidl::android::hardware::thermal::IThermal::BnThermal;
use binder::BinderFeatures;
use log::info;

use thermal_mainline_core::service::ThermalService;

fn main() {
    android_logger::init_once(
        android_logger::Config::default()
            .with_tag("ThermalHalMainline")
            .with_max_level(log::LevelFilter::Info),
    );

    binder::ProcessState::set_thread_pool_max_thread_count(2);
    binder::ProcessState::start_thread_pool();

    let service = ThermalService::new_default();
    let binder = BnThermal::new_binder(service, BinderFeatures::default());

    let service_name = "android.hardware.thermal.IThermal/default";
    binder::add_service(service_name, binder.as_binder())
        .expect("Failed to register android.hardware.thermal.IThermal/default");

    info!("Registered {service_name} (AIDL V3 Rust event-driven HAL)");
    binder::ProcessState::join_thread_pool();
}
