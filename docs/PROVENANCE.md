# Where this code comes from

Ferrisight is a port of [Glances](https://github.com/nicolargo/glances) 4.5.5 by Nicolas Hennion and its contributors.
It was written with the Glances source open, so we treat it as a derived work and publish it under the same license,
**LGPL-3.0-only**.

**Translated**
- `auto_unit` in `src/tui/bars.rs`, from `glances/globals.py`: the same table, thresholds and order.

**Written from the Glances source**
- The layout of the terminal UI and its hotkeys, from `glances/outputs/glances_curses.py` and the plugins' `msg_curse`
  methods. The notes are in [GLANCES_TUI_LAYOUT.md](GLANCES_TUI_LAYOUT.md).
- The color thresholds, 50, 70 and 90 percent, which are also in Glances' example configuration.
- The CPU formula for containers, from the Docker engine in `glances/plugins/containers`.
- The plugin names, the `/api/4/*` routes and most field names, kept so that Glances clients keep working.

**New here**
- Reading the process table straight from `/proc`, and collecting only what is on the screen.
- History that survives a restart, the flight recorder with replay and diff, and learned baselines.
- Alerts that name a process, and OOM forensics.
- The web console, the fleet view, the GPU views and `--redact`.

Many comments say that something "mirrors" or "matches" Glances. They describe what it does. We have not traced every one
of them back to a line of Glances, so if you know of a closer relation than this page admits, please open an issue.

Every dependency is under a permissive license; `just audit` checks that.
