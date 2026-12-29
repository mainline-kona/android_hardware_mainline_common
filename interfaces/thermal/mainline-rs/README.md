# Mainline Rust Thermal AIDL V3 HAL (`mainline-rs`)

Generic, event-driven `android.hardware.thermal` AIDL V3 HAL (`android.hardware.thermal-service.mainline-rs`) for mainline Linux Android devices.

## Features

- **Event-driven Linux Thermal Generic Netlink** (`CONFIG_THERMAL_NETLINK=y`) + `CLOCK_MONOTONIC` adaptive `timerfd` heartbeat (30 s idle / 2 s warm / 1 s throttling; never wakes deep sleep).
- **ADPF Skin Temperature Forecasting (`forecastSkinTemperature(0..60 s)`)** using an exponentially-weighted linear slope with physical slew clamping and first-order RC damping.
- **Composite `VIRTUAL-SKIN` sensor** blending multiple PCB skin thermistors with safety-floor clamping.
- **Hot & cold hysteresis** thresholds (including Li-ion battery cold protection).
- **Declarative JSON configuration** at `/vendor/etc/thermal_info_config.json` with built-in mainline fallback defaults.
- **Live diagnostics** via `dumpsys android.hardware.thermal.IThermal/default` and automatic dead-client cleanup via `binder::DeathRecipient`.

## Device Integration

```makefile
PRODUCT_PACKAGES += \
    android.hardware.thermal-service.mainline-rs

PRODUCT_COPY_FILES += \
    $(DEVICE_PATH)/configs/thermal_info_config.json:$(TARGET_COPY_OUT_VENDOR)/etc/thermal_info_config.json
```

Add to `sepolicy/vendor/hal_thermal_default.te`:
```te
allow hal_thermal_default self:netlink_generic_socket create_socket_perms_no_ioctl;
```
