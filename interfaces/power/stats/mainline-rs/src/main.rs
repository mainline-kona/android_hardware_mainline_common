// SPDX-FileCopyrightText: The LineageOS Project
// SPDX-License-Identifier: Apache-2.0

use android_hardware_power_stats::aidl::android::hardware::power::stats::IPowerStats::BnPowerStats;
use binder::BinderFeatures;
use log::info;

use power_stats_mainline_core::service::PowerStatsService;

fn main() {
    android_logger::init_once(
        android_logger::Config::default()
            .with_tag("PowerStatsMainline")
            .with_max_level(log::LevelFilter::Info),
    );

    binder::ProcessState::set_thread_pool_max_thread_count(2);
    binder::ProcessState::start_thread_pool();

    let service = PowerStatsService::new_default();
    let binder = BnPowerStats::new_binder(service, BinderFeatures::default());

    let service_name = "android.hardware.power.stats.IPowerStats/default";
    binder::add_service(service_name, binder.as_binder())
        .expect("Failed to register android.hardware.power.stats.IPowerStats/default");

    info!("Registered {service_name} (AIDL V2 Rust zero-polling HAL)");
    binder::ProcessState::join_thread_pool();
}
