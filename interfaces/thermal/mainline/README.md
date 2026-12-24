# Mainline Thermal AIDL HAL

Generic Android Thermal AIDL V3 HAL (`IThermal/default`) backed by Linux
`/sys/class/thermal/thermal_zone*` and `/sys/class/thermal/cooling_device*`.

## Packaging

- Binary: `/vendor/bin/hw/android.hardware.thermal-service.mainline`
- Init service: `vendor.thermal-mainline`
- VINTF: `android.hardware.thermal::IThermal/default` (version 3)

Add `android.hardware.thermal-service.mainline` to `PRODUCT_PACKAGES` and
include `hardware/mainline/common` in `PRODUCT_SOONG_NAMESPACES`.
