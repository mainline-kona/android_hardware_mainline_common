# AGENTS.md - interfaces/thermal/mainline

Read this file and `INITIAL_IMPLEMENTATION.md` before editing this HAL.

- Keep `INITIAL_IMPLEMENTATION.md` unmodified (it is a one-time design brief).
- Probe thermal zones and cooling devices dynamically from `/sys/class/thermal`;
  do not hardcode board-specific zone indices.
- Follow `implementing-generic-hals`, `code-style`, and `git-commit-style`
  skills.
