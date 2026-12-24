# AGENTS.md - libraries/libwifi-hal-desktop

Read this file before editing `libwifi-hal-desktop`.

- Keep the module name `libwifi-hal-desktop` so AOSP's Wi-Fi HAL links it when
  `BOARD_WLAN_DEVICE := desktop`.
- Keep the implementation generic over standard Linux nl80211; do not add
  board-specific driver hacks.
- Follow `implementing-generic-hals`, `code-style`, and `git-commit-style`
  skills.
