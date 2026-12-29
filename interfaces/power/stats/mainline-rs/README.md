# Mainline Rust PowerStats AIDL V2 HAL (`mainline-rs`)

Generic, zero-polling `android.hardware.power.stats` AIDL V2 HAL (`android.hardware.power.stats-service.mainline-rs`) for mainline Linux Android devices.

## Features

- **Zero background threads / zero wakeups** — purely pull-based Binder service.
- **Pluggable sysfs residency providers** (gracefully skipped if absent on a given board):
  - **`qcom_stats`**: SoC sleep states (`AOSD`, `CXSD`, `DDR`) and subsystem sleep states (`MPSS`, `ADSP`, `CDSP`, `SLPI`, `APSS`) from `system_sleep_stats` / `subsystem_sleep_stats` (19.2 MHz QTimer ticks → ms).
  - **`cpuidle`**: Per-cluster CPU idle states (`WFI`, `cpu-sleep`) from `/sys/devices/system/cpu/cpu{N}/cpuidle/state*`.
  - **`devfreq`**: GPU/bus OPP residency and transition counts from `/sys/class/devfreq/<dev>/trans_stat`.
- **Declarative JSON config** at `/vendor/etc/power_stats_config.json` with safe auto-discovery fallback.
- **Live diagnostics** via `dumpsys android.hardware.power.stats.IPowerStats/default`.

## Device Integration

```makefile
PRODUCT_PACKAGES += \
    android.hardware.power.stats-service.mainline-rs

PRODUCT_COPY_FILES += \
    $(DEVICE_PATH)/configs/power_stats_config.json:$(TARGET_COPY_OUT_VENDOR)/etc/power_stats_config.json
```
