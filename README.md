# Ferrisight

A cross-platform system monitor written in Rust — a terminal dashboard, a web
console, a REST API, and a fleet view, in one binary with nothing else to
install.

Ferrisight started as a port of [Glances](https://github.com/nicolargo/glances)
and kept its shape — a plugin-based stats core, the `/api/4/*` REST surface,
the four-region layout — then went further: hours of built-in history, a
flight recorder you can replay, learned per-machine baselines, and alerts that
name the process responsible. Where glances is built on `psutil` and `curses`,
Ferrisight is built on `sysinfo` and `ratatui`.

**Platforms:** Linux and macOS, both gated in CI (build, tests, clippy
`-D warnings`). macOS uses native backends where the generic ones fall short:
battery via `pmset`, WiFi via `system_profiler`, temperatures via IOKit,
usernames via `getpwuid_r`. Windows builds and passes the same tests; its
snapshots and its server have been run and read, but nobody has watched the
terminal UI there, so treat that as untested. What only Linux offers (PSI, RAID,
IRQ, SMART, ports, connections, OOM kills, USB, cloud) reports empty elsewhere
rather than failing, and a value a system doesn't tell is `null`, not 0. One
exception: macOS shows the CPU and memory of other users' processes only to root,
and without it they read 0.

---

## What makes it different

- **History that survives** — every server keeps ~3 hours of metrics in memory
  (~230 KB) and flushes them to disk, so charts show the last hour the moment
  you open a page, not "since you opened the tab". Downsampling keeps bucket
  *peaks*, so spikes never average away.
- **A flight recorder with replay** — the last ~10 minutes of snapshots are
  always being recorded, without the process tree and thread lists, which are
  too large to keep. `←`/`→` scrubs the dashboard back through time, `=` diffs any past moment against now, and `W` writes a black box you
  can reopen anywhere with `--replay`.
- **Alerts that name the culprit** — every episode records who caused it:
  `cpu 96% ↳ yes (pid 302598) 101%`. Top CPU process for cpu/load, top memory
  for mem/swap, busiest-IO process for iowait, hottest sensor for temperature.
- **Learned baselines, not just thresholds** — a zero-config EWMA model of
  what's normal *for this machine*, learned from its first 200 samples and
  persisted across restarts. A 50% CPU spike
  on a box that idles at 3% reads as `● unusual · cpu` even though no fixed
  threshold would fire.
- **OOM-kill forensics** — when a process vanishes, the kernel log knows why.
  Kills surface as critical alerts naming the victim and its RSS.
- **It profiles itself** — `_timings.<plugin>` reports what each plugin cost
  this tick. That feature immediately caught its own worst bug: a motherboard
  EC chip answering hwmon reads at ~80 ms per walk, blocking every tick.
- **One binary, three faces** — the same snapshot drives the TUI, the web
  console, the REST/Prometheus endpoints, the fleet roster, and the black box.

## Install

Requires **Rust 1.95 or newer** (verified: 1.95 builds from a clean checkout,
1.93 does not). No system packages beyond a Rust toolchain — TLS is rustls,
NVIDIA support loads NVML at runtime if it is there, and Docker is reached
over its socket, so a bare `rust:latest` container builds it in about a
minute.

```bash
cargo install --git https://github.com/korapando/ferrisight --locked
```

Or from a clone, which the `just` recipes below need, too:

```bash
git clone https://github.com/korapando/ferrisight && cd ferrisight
cargo install --path . --locked          # or: just install
```

`just --list` shows every recipe (`just tui`, `just server`, `just fleet …`,
`just ci`, `just bench`).

## Screenshots

The terminal dashboard — everything about one machine on one screen:

![The ferrisight TUI: CPU, memory, swap and load gauges on top, with network, disk, filesystem and sensor panels beside a sortable process list](docs/img/tui.png)

The web console at `http://localhost:61208/`, same data, deep-linkable views:

![The ferrisight web console: gauge panels for processor, memory, swap and load with live history charts, plus GPU, network, disk, filesystem, thermal and alert panels](docs/img/console.png)

Charts state their own scale and units, hovering reads out every series at one
instant, and dragging (or the wheel) zooms every chart on the page together:

![The console's CPU view: a tall CPU history chart with labelled percentage and time axes, a usage breakdown, a per-core strip and a per-core heatmap](docs/img/console-cpu.png)

`--fleet` gives one URL for every machine, with a comparison chart across hosts:

![The fleet page: a comparison chart with one line per host above per-host cards showing verdict, CPU, memory, load and uptime](docs/img/fleet.png)

Every image above was captured with `--redact`, which is why the hostname is
`host` and the addresses are in a documentation range — see
[Redacting a snapshot](#redacting-a-snapshot). The terminal picture was taken in
a container with a small database benchmark, a worker and two web servers. They regenerate from the repo:
`contrib/tui-shot.py` renders a TUI frame to HTML for screenshotting, and the
web pages are captured with a headless browser.

## Performance

Measured head-to-head in December 2026 on a 16-core, 32-thread AMD 9950X3D
workstation (Linux, ~930 processes / ~5,150 threads) with `just bench-tui`: every
monitor at the same 3s refresh, in the same 200×50 pty, over the same 120s window.
CPU is a delta from `/proc/<pid>/stat` (`utime+stime+cutime+cstime`, so forked
helpers count) — not `ps`, whose `%CPU` is a lifetime average that flatters
whichever process started first.

| Monitor | CPU (of one core) | RSS |
|---------|------------------|-----|
| btop 1.4.6 | **0.50%** | 29.6 MB |
| **ferrisight --lean** | 0.62% | 24.1 MB |
| bottom 0.12.3 | 1.07% | 31.2 MB |
| htop 3.4.1 | 1.65% | **13.6 MB** |
| **ferrisight** (all plugins) | 1.67% | 53.9 MB |
| glances 4.5.5 | 3.30% | 66.8 MB |

**btop needs less than we do.** In August it was the other way round; measured again,
it has the lowest CPU time in this table, and htop the smallest memory. Of the six,
`ferrisight --lean` comes second in both.

Both ferrisight rows are the same binary; only the plugin set differs.
`--lean` collects what a classic monitor shows (cpu, per-core, memory, swap,
load, network, disk IO, filesystems, sensors, processes) — the like-for-like
comparison against htop/btop/bottom. The default row adds GPU (NVML, per
process), containers, SMART, OOM forensics, ports⇄process, sockets, PSI, IRQ,
battery, wifi, cloud metadata and more; NVML alone accounts for ~20 MB of
that RSS.

Server mode, both serving a client polling every 5s:

| Mode (`just bench`) | Ferrisight | Glances 4.5.5 |
|------|-----------|---------------|
| Server, polled every 5s (90s window) | **1.29% CPU · 79 MB** | 1.65% CPU · 98 MB |
| Server, nothing watching (`--idle`) | 0.11% CPU · **73 MB** | **0.08% CPU** · 86 MB |
| One-shot snapshot | **0.8 s** · 79 MB peak (all plugins) | 2.4 s · **58 MB** peak (3 plugins) |
| Install size | 9.9 MB binary | ~5 MB in site-packages, its dependencies and a Python runtime |

Run it yourself — the script measures whatever monitors it finds installed:

```bash
just bench              # server mode, polled (what a real client does)
just bench --idle       # nothing watching: exercises lazy collection
just bench-tui          # TUI mode (+ btop/bottom/htop if installed)
```

Three notes on reading those numbers honestly. **Half of a
one-shot is waiting**: it watches the machine twice for 0.2 s, because rates over
less than that are noise.
**Idle is close, not a win**:
ferrisight keeps collecting every 30s when unwatched to keep data warm, and
that costs a little more than glances doing nothing at all. And **a fleet
member never idles** — the hub polls it every few seconds, so lazy collection
stays disengaged by design.

### macOS is a different problem, and mostly not ours

The same measurements on an M1 Max (751 processes) say something worth knowing
before anyone tries to optimise it:

| What | Cost |
|---|---|
| `sysinfo` process enumeration, hot loop | **6.3 ms** — the floor; asking it for less changes nothing |
| …everything we ask for on top | +0.5 ms (per-process disk usage; `cmd`/`exe`/`user` are free after the first pass) |
| CPU + memory refresh | 0.0 ms |
| The identical refresh, **sleeping 2 s between calls** | **32 ms** |
| Actual CPU cost of the running monitor | **1.70% of one core** |

That fourth row is the whole story. The same call costs 6.9 ms in a tight loop
and 32–35 ms when it sleeps between ticks, with no code change: on Apple
Silicon a thread that wakes periodically is scheduled onto efficiency cores at
a low clock, while one that never yields stays on performance cores. So a Mac's
`_timings` shows a ~35 ms tick that is **not** waste, and no amount of asking
for fewer fields will move it — we measured that too: 0.5 ms of it.

Two consequences. `--lean` barely helps on macOS (1.65% against 1.70%),
because what costs is the process enumeration that both configurations do. And
a `/proc`-style rewrite has far less headroom here than it did on Linux:
sysinfo already goes through `libproc`, which is what a hand-written reader
would use, so there is no second pass to eliminate. `cargo run --release
--example refreshbench` reproduces all of the above.

Where the speed comes from, in the order it matters:

- **The process table is read directly from `/proc`** on Linux, not through
  `sysinfo`: one pass that returns CPU, RSS, nice, core, thread count and
  start time together, so nothing is read twice. That alone took a tick on
  this box from 26.5ms to 15.8ms. RSS comes from `statm`, which is the number
  `ps` and `htop` report.
- **Collection follows the viewport.** Thread trees are a
  `/proc/<pid>/task` walk per row; the TUI tells collection which rows it has
  expanded and only those pay for one — another ~4ms per tick. Remote clients
  say the same thing over HTTP (`/api/4/all?detail=<pid>`), so a server serving
  a web console walks nothing.
- **Slow devices don't hold up the tick.** Public IP, ping, Docker stats, SMART
  ioctls, hwmon walks and cloud metadata run on background threads at their own
  cadence, so a slow device delays its own panel and nothing else. Two
  exceptions: the very first sample waits for some of them, and the sizes of
  folders you ask for are added up on the tick.
- **`_timings` in every snapshot** reports what each plugin cost this tick, in
  microseconds. Every number above was found by reading it.

## How it compares

Capability comparison against the versions installed on the test machine
(glances 4.5.5, btop 1.4.6, bottom 0.12.3, htop 3.x). These tools are all
excellent at what they do — glances has a far broader exporter ecosystem and
runs on Windows, btop is the best-looking single-machine TUI, and bottom has
the most configurable widget layout. Corrections welcome.

| | Ferrisight | glances | btop | bottom | htop |
|---|---|---|---|---|---|
| Terminal dashboard | ✓ | ✓ | ✓ | ✓ | ✓ |
| Process tree / threads | ✓ | ✓ | ✓ | ✓ | ✓ |
| Web dashboard | ✓ | ✓ | — | — | — |
| REST API | ✓ | ✓ | — | — | — |
| Prometheus endpoint | ✓ built in | ✓ via exporter | — | — | — |
| Multi-host view | ✓ grid + comparison chart | ✓ browser (one host at a time) | — | — | — |
| Hours of built-in history | ✓ | — | — | — | — |
| History survives restart | ✓ | — | — | — | — |
| Flight recorder + replay | ✓ | — | — | — | — |
| Time-travel diff | ✓ | — | — | — | — |
| Alert log | ✓ with culprit | ✓ | — | — | — |
| Learned baselines / anomalies | ✓ | — | — | — | — |
| OOM-kill forensics | ✓ | — | — | — | — |
| Per-plugin self-profiling | ✓ | — | — | — | — |
| GPU (NVIDIA) | ✓ NVML + per-process | ✓ | ✓ | ✓ | — |
| Single binary | ✓ | — (Python) | ✓ | ✓ | ✓ |
| Windows | tests only | ✓ | — | ✓ | — |

## Usage

```bash
# Interactive TUI dashboard (default)
ferrisight

# One-line health summary for tmux status bars / prompts, and a health check
# with Nagios-style exit codes (0 ok, 1 strained, 2 critical)
ferrisight --brief
ferrisight --check || echo "box is unhappy"

# One-shot JSON snapshot. One-shots wait (bounded, ≤3s) for async probes —
# public IP, cloud detection, latency ping — so the document is complete.
ferrisight --stdout-json
ferrisight --stdout-json --stdout cpu,mem --compact     # agent-friendly

# NDJSON stream: one snapshot per line, until interrupted
ferrisight --stdout-json --watch --time 2 --stdout cpu,alerts | jq .

# REST API + web console + Prometheus at /metrics
ferrisight --server --port 61208

# Fleet: one URL showing every machine (each member runs --server)
ferrisight --server --port 61208 --fleet host-a:61208,host-b:61208
ferrisight --fleet host-a:61208,host-b:61208            # TUI grid instead

# Attach the full TUI to one remote host
ferrisight --client host-b:61208

# Reopen a black-box dump written with `W`
ferrisight --replay ~/.local/share/ferrisight/blackbox-20260802-014521.ndjson

# Background monitoring, minimal overhead (idles near 0% with no clients)
ferrisight --daemon --port 61208

# Export every tick to CSV / StatsD / InfluxDB
ferrisight --server --export csv --export-csv-file /tmp/ferrisight.csv
```

`contrib/` holds the pieces you'd want on a real machine:

| File | What it is |
|---|---|
| `ferrisight.toml` | Annotated example config — every option with its default. Copy to `~/.config/ferrisight/ferrisight.toml` and delete what you don't need; the file, every section and every key are optional. |
| `ferrisight.1` | Man page, generated from the CLI definition (`just man` regenerates, `just install-man` installs it). |
| `ferrisight.service` | systemd unit. |
| `com.ferrisight.daemon.plist` | launchd agent for macOS. |
| `prometheus.yml`, `grafana-datasource.yml` | Optional wiring for the `/metrics` endpoint. |
| `tui-shot.py` | How the terminal screenshot is produced (`bench/onpty.py` does the same for the benchmarks). |

CLI flags beat the config file, which beats the built-in defaults — so
`--time 1` overrides `refresh_interval`. A malformed config is reported and
ignored rather than fatal: a monitor that won't start because of a typo is a
worse monitor.

## Exposing the server safely

A monitor is a detailed description of the machine it watches. `--server`
serves, to anyone who can reach the port: processes with the first 200
characters of their **command line** (which is where credentials passed as
arguments live),
listening ports with their owning PIDs, open connections, container names,
mounted filesystems, the kernel version and the host's public IP. All of it
is read-only — process actions like kill and renice exist only in the local
TUI and have no HTTP route — but reading is the whole risk here.

It binds every interface by default, because a monitor you can't reach from
another machine isn't much use. Two flags make that deliberate rather than
accidental:

```bash
# Require a token for everything that carries data: the API, /metrics and
# all other routes. The console's empty page loads without it and asks for
# it. Accepted as `Authorization: Bearer <t>` or `?token=<t>`, so a browser
# and curl both work; the console picks the token out of its own URL, keeps
# it for the session, and strips it from the address bar. Also read from FERRISIGHT_TOKEN, so it need not sit in the
# process list — where, as above, anyone reading this API would find it.
ferrisight --server --token "$(openssl rand -hex 24)"

# Or keep it off the network entirely and reach it through an SSH tunnel.
ferrisight --server --bind 127.0.0.1

# One interface only — a tailnet address, say, rather than every network.
ferrisight --server --bind 100.x.y.z
```

`--token` also travels: `--client` and `--fleet` send it to the hosts they
poll, so one shared secret covers a fleet. Started on a reachable address
with no token, the server logs a warning naming what it just published.

There is no TLS: terminate it at a reverse proxy, or use a network that is
already private (a tailnet, a VPN, an SSH tunnel). Treat a token as
protection against a stray port scan, not as an authorization system — it is
one shared secret with no rotation, no per-user identity and no audit trail.

## What it asks the network

Nothing it measures is sent anywhere unless you configure an output for it.
Two plugins do talk to the internet, and you can turn them off:

- **`ip`** asks `https://4.icanhazip.com` once per start for this machine's
  public address, and pings `1.1.1.1` every five seconds for the latency.
- **`cloud`** asks the provider's metadata service, on AWS and Google Cloud
  machines only.

```bash
ferrisight --disable-plugin ip --disable-plugin cloud
```

## Just the GPUs

Three shapes, for three different questions: what are my cards doing right now,
what exactly is on them, and how did they get here.

```bash
ferrisight --gpu            # one line per card, then exit
ferrisight --gpu 0.5        # …repeating twice a second, like `gpustat -FP -i 0.5`
ferrisight --gpu-verbose    # clocks, and a row per process with its PID and SM%
ferrisight --nvtop          # full-screen: history charts + who holds the VRAM
```

```
basalt  Sat Aug 15 2026  12:00:00   driver 595.00  cuda 13.2
[0] NVIDIA GeForce RTX 5090 |  54°C, fan   0 %, util   0 %,  33 / 575 W |  16888 /  32607 MiB | VLLM::EngineCore(16220M)
```

Three groups, not seven fields: identity, then temperature/fan/utilisation/power,
then memory, then whatever holds it. Bars divide the groups and commas divide the
readings inside the cluster, which is what makes the line scannable rather than
merely colourful.

Those blocks are the *piped* output, which is why the fan and utilisation are
named. On a terminal they are a bare `0 %, 0 %` and the colour tells them apart
— cyan against green. The label and the hue do the same job, so you get exactly
one of them, and a log file is never left with two percentages and no way to
know which is which.

`--gpu` is deliberately small enough to leave running in a corner: two plugins,
no dashboard, and **two lines whose height never changes**, so the frame does
not jump when a job starts or exits. With an interval it takes the alternate
screen the way `gpustat -i` does, so the frame is pinned instead of scrolling
past your prompt; `q`, `Esc` or `Ctrl-C` restores the terminal exactly. Piped, it
prints one block after another with no escape codes and no screen switching, so
`--gpu 1 | while read -r line; do …` still works. Fractional intervals are
allowed here — half a second is reasonable when a card is the only thing you're
watching.

`--gpu-verbose` trades that fixed height for detail: clock speeds, and one row
per process carrying its PID, full command and SM share. It fits itself to the
terminal, giving up the vendor prefix, then the clocks, then the device name —
never a reading.

```
basalt  Sat Aug 15 2026  12:00:00   driver 595.00  cuda 13.2
[0] NVIDIA GeForce RTX 5090 |  54°C, fan   0 %, util   0 %,  33 / 575 W |  16888 /  32607 MiB | gfx  180 mem   405 MHz
    VLLM::EngineCore(1134529)   16220 MiB
```

`--nvtop` (or `N` from the normal dashboard) gives one panel per device: the
instantaneous numbers, a VRAM bar, a band of history charts, and the processes
holding the card with their per-process SM%.

```
┌ GPUs ─  charts 0–100 · last 9:00 · N/Esc close ────────────────────────────────┐
│[0] NVIDIA GeForce RTX 5090  71°C  fan 62%  94%  402/575W  gfx 2520 mem 1750 MHz│
│vram 20.0G / 32.0G  ████████████████████████████████████████████▌░░░░░░░░░░░░░  │
│util  94%  max 98%      vram  62%  max 90%      temp  71°C  max 74°C            │
│⣠⣴⣾⣿⣷⣶⣤⡀⠀⠀⠀⠀⣀⣴⣶⣿⣿⣶⣦⣀   ⠀⠀⠀⠀⠀⣀⣀⣤⣤⣴⣶⣶⣾⣿⣿⣿⣿⣿⣿⣿   ⠀⠀⠀⣀⣤⣶⣾⣿⣿⣷⣶⣤⣀⡀⠀⠀⠀⣀⣤⣶      4212 python3   19.0G  │
└────────────────────────────────────────────────────────────────────────────────┘
```

Utilisation on its own is ambiguous, which is why there is a chart per series
rather than one: a card at 100% with flat VRAM is computing, one whose VRAM is
climbing is filling up, and one whose temperature climbs while utilisation falls
is about to throttle. Those are three different situations and one line cannot
tell them apart. Every chart shares a 0–100 domain and one time axis, so the
ceiling and the window are stated once in the title bar instead of four times per
card. A narrow terminal gives up whole charts from the right — power first, then
temperature — rather than squeezing four illegible ones side by side.

`B` then `gpu` turns the same data ninety degrees: one card gets the full width,
its series stacked on a shared time axis with cur/avg/max apiece, and `+`/`-`
zoom into the newest half of the window. `N` is for *which card*; `B` is for
*when*. Both read the snapshot the GPU plugin already produces, so opening
either costs nothing extra.

All of them follow the colour rule used throughout: utilisation and VRAM are
**work**, not distress — a card at 100% serving a model is healthy, so they
never go red. Only temperature and fan speed have a danger ladder, so red means
heat.

Two more rules hold across these views. **Bold means elevated**, and nothing
else — so an idle card carries no bold at all. And a limit or a total never
changes, so it is not a reading: it recedes with the labels while the live
figure keeps the colour. A `/` therefore always means "out of"; two independent
readings that share a field get named instead (`gfx 180 mem 405 MHz`).

## Getting told about it

Alerting has always been in here — severity ladders, episodes with a start and
an end, learned per-box baselines, and the culprit process behind each one —
but until now it could only put that on a screen. `--alert-webhook` posts a
JSON document when an episode opens and again when it closes:

```bash
ferrisight --server --alert-webhook https://hooks.slack.com/services/…
ferrisight --daemon --alert-webhook http://ops.internal/ferrisight \
           --alert-webhook-level critical      # skip warnings
```

```json
{
  "text":     "CRITICAL: cpu on web-3 at 97.4% — ffmpeg (pid 4212) 97%",
  "content":  "CRITICAL: cpu on web-3 at 97.4% — ffmpeg (pid 4212) 97%",
  "source":   "ferrisight",  "event":    "opened",
  "metric":   "cpu",         "severity": "critical",
  "peak":     97.4,          "unit":     "%",
  "culprit":  "ffmpeg (pid 4212) 97%",
  "hostname": "web-3",       "started":  "2026-08-03T17:10:43-07:00",
  "duration_s": null
}
```

Slack renders `text`, Discord renders `content`, and both ignore the fields
they don't know — so an incoming-webhook URL from either works directly, with
no adapter, while anything else gets the structured form. The close event adds
`duration_s` and reads `resolved: cpu on web-3 (peak 97.4%, lasted 4m10s)`.

Note what the message names: **which process caused it**. That is the question
an alert usually leaves you to go and answer yourself.

Delivery never blocks collection and keeps its order: events go to one worker
thread over a bounded channel, so collection only ever does a non-blocking
send, and "resolved" can never arrive before the alert it resolves. If an
endpoint stops keeping up, events are dropped with a warning rather than
queued without bound — this is notification, not a delivery guarantee. With
`--redact`, what leaves the machine is redacted too.

## Redacting a snapshot

`--redact` removes what identifies the machine and what leaks secrets, at the
point the snapshot is produced — so the TUI, the web console, the REST API,
`/metrics`, the exporters and a `--stdout-json` dump all see the same redacted
document. Recordings opened with `--replay` and machines watched with `--client`
or `--fleet` are redacted as they come in.

| Replaced | With |
|---|---|
| Hostname, wherever it appears (including inside other processes' output) | `host` |
| Public and private addresses | a documentation range (`203.0.113.x`, `2001:db8::x`) |
| Login names of people (service accounts keep their names) | `user1`, `user2`, … |
| Home directories in paths | `/home/user` |
| Wifi SSID, disk serial numbers, cloud instance identifiers | placeholders |
| Other machines named in a command line (`--fleet box.tailnet.ts.net`, `ssh me@nas.lan`) | `host.example` |
| Values after `--token`, `--password`, `KEY=…`, `Authorization: Bearer`, and secrets inside a URL | `***` |
| Fleet host names and targets | `host-1`, `host-2`, … (consistently across the roster and its history) |

What survives is what makes the output useful: distribution and kernel, CPU
model, PIDs, program names, ports, sizes and rates.

Three honest limits. It replaces values rather than encrypting them, so redacted
output cannot be un-redacted and two machines may look alike — that is the
point. It finds a secret by the name in front of it, and by the short flags of
`mysql`, `curl`, `sshpass` and `redis-cli`; one that only its own program
recognizes survives. And it targets identity and
secrets, not every private detail: a project directory name under `/home/user`
survives, so give an image a look before publishing it.

## Keyboard

The web console speaks the same language as the TUI: `1`–`9` switch views,
`/` filters, `c`/`m`/`i`/`t` sort, `[`/`]` change the time range, `Space`
freezes, `?` opens the key sheet.

| Key | Action |
|-----|--------|
| `q` | Quit (Esc does **not** quit) |
| `?` | Help overlay (scrollable) |
| `Space` | Freeze display / return live (recording continues) |
| `←` / `→` | Time-scrub the last ~10 min (auto-pauses) |
| `=` | Diff the scrubbed moment vs now (metrics, appeared/gone, movers) |
| `W` | Black-box dump to `~/.local/share/ferrisight/blackbox-*.ndjson` |
| `Enter` | Process detail pane |
| `N` | Full-screen GPU view — util/VRAM/temp/power charts per card, and who holds it |
| `B` | Full-screen graphs — `h`/`l` cycles metric (incl. the `gpu` page and `cores` heatmap), `+`/`-` zooms |
| `[` / `]` | Faster / slower refresh interval (1–30s) |
| `C` | Cycle color theme |
| `j`/`k` | Cursor down/up (vim) |
| `PgUp`/`PgDn`/`Home`/`End` | Page / jump through the process list |
| Mouse | Wheel scrolls, click selects, click header sorts |
| `*` | Follow selected process across sorts |
| `h`/`l` | Collapse/expand (tree mode) |
| `c`/`m`/`p`/`u`/`a`/`i`/`o`/`t` | Sort by CPU / mem / name / user / auto / IO / core / time |
| `0` | Cycle layout preset: full / compact / focus |
| `1` | Expand per-CPU view · `G` per-GPU strip · `2` sidebar · `3` quicklook |
| `v`/F5 | Process tree view · `e` expand threads · `/` full command line |
| `x` | Kill: `[y/t]erm [K]ill [h]up [i]nt [n]o` signal picker |
| `+`/`-` | Adjust process nice priority |
| `f` | Filter processes (regex) · `E` erases |
| `b` | Bits/s vs bytes/s for network rates (bytes is the default) |
| `n`/`d`/`s`/`g`/`D`/`z` | Toggle network / disk / sensors / GPU / containers / process list |
| `P`/`K`/`Q`/`F`/`A`/`r`/`R` | Toggle ports / connections / IRQ / folders / AMPS / SMART / RAID |
| `S` | Sparklines · `w` ALERTS panel · `V` process I/O columns |
| `Ctrl-N`/`Ctrl-P` | Scroll expanded per-CPU list |

## Built-in history

Every server keeps recent history in memory and serves it columnar:

```bash
curl 'localhost:61208/api/4/history?range=3600&points=400'   # this host
curl 'localhost:61208/api/4/fleet/history?range=1800'        # every host
```

It flushes to `~/.local/share/ferrisight/history.json` every ~5 minutes and
reloads at startup, so restarting the service doesn't blank the charts.
Reload is defensive: series are matched by name (adding metrics can't
misalign old data), samples older than 6 hours are discarded rather than
drawn as if recent, and a corrupt file starts fresh instead of failing boot.

### Longer-term history (optional)

For retention beyond that window, alerting, or weeks-scale correlation, every
host already exposes Prometheus metrics:

```bash
# edit contrib/prometheus.yml with your hosts, then:
docker compose -f docker-compose.observability.yml up -d
# Grafana → http://localhost:3000 (admin/admin), datasource pre-provisioned
```

## Configuration

`~/.config/ferrisight/ferrisight.toml`. The terminal dashboard picks up changes
without a restart; a server reads the file when it starts:

```toml
[general]
refresh_interval = 3

[processes]
# Defaults: 100 in the TUI (scrollable), 150 in server mode, 20 for one-shots.
# max_processes = 20
sort_by = "cpu"
# filter = "python.*"

[ports]
# TCP listeners are always collected. Opt in to unconnected UDP sockets;
# restart ferrisight after changing this collection setting.
include_udp = false
# false leads with known app/dev servers and conditional named services,
# leaves uncategorized listeners next, and sinks static infrastructure such as
# SSH/DNS/IPP near the bottom; true restores plain port-number order.
show_system = false
# Hide static infrastructure rows entirely (the footer still counts them).
hide_infra = false
# PORTS content-row cap (minimum 1); a clipped list always uses the final row
# for its footer. Values below 1 are treated as 1.
# max_rows = 10  # unset uses 10

[server]
port = 61208
enabled = false

[theme]
# ANSI names or #RRGGBB hex (truecolor terminals):
ok = "green"
careful = "blue"
warning = "magenta"
critical = "red"
separator = "dark_gray"
# …or start from a preset: ferrisight --theme nord
# (glances, nord, dracula, gruvbox, solarized, tokyo-night, catppuccin,
#  light, high-contrast)
```

Panel toggles, sort key, theme and layout persist per machine in
`~/.config/ferrisight/session.json`; the web console keeps the same state per
browser.

<details>
<summary><b>Full feature list</b> (29 plugins, TUI details, output backends)</summary>

### Stat plugins

- **Core**: CPU (with the real user/system/iowait split from `/proc/stat`,
  mach ticks or `GetSystemTimes`), per-core CPU, memory, swap, load average, system identity,
  uptime, quicklook summary
- **Network**: network I/O, public IPv4, listening TCP ports **with owning
  process** (socket-inode join, like `ss -p`; optional UDP via `[ports]`),
  connection states, WiFi signal
- **Storage**: disk I/O, filesystems (usage via `statvfs` with psutil's
  formula, so percentages agree with `df` — ext4's root-reserved blocks aren't
  counted as used), SMART health, RAID status, folder sizes
- **Processes**: full process list with cmdline, per-process I/O rates,
  inline thread expansion, htop-style process tree
- **Hardware**: NVIDIA GPU via NVML (temp, power, VRAM, fan, live clocks,
  per-process VRAM + SM%), temperature sensors, USB devices, battery
- **Pressure**: PSI stall information (`/proc/pressure`, cpu/memory/io)
- **Containers**: Docker with cgroup-limit-aware memory (`MEM%` against a real
  limit, OOM-risk colored) and near-OOM alerts before the killer fires
- **Kernel events**: OOM-kill forensics from the kernel log
- **Cloud**: AWS/GCP/Azure instance metadata detection
- **Applications**: AMPS process-group monitors

### Output backends

- **TUI** — ratatui + crossterm, glances-exact four-region layout
- **Web console + fleet roster** — served from the binary, no CDN or build step
- **REST API** — `/api/4/*`, glances-compatible route names
- **Prometheus** — `/metrics`, every stable numeric
- **stdout** — formatted table, JSON, NDJSON stream, CSV
- **Exporters** — CSV file, StatsD UDP, InfluxDB line protocol

### TUI highlights

- Full process-list scrolling with a `[start-end/total]` indicator; mouse
  wheel, click-to-select, click-header-to-sort
- **Honest sparklines** — percent series on a fixed 0–100 scale so flat-100%
  and flat-0% differ; temperature uses a minimum span so a ±1° wobble isn't a
  full-height zigzag; downsampling max-pools so spikes survive
- **Severity-gradient traces + peak-hold markers** — a spike glows red inside
  a calm trace and leaves a VU-meter tick at the high-water mark
- **Health verdict** that names the culprit (`● strained · iowait`), computed
  across CPU/MEM/swap/iowait/PSI/load/temperature
- **GPU activity is "cool"** — utilization, VRAM and power use a green→blue
  ladder, never red: a card at 100% serving an LLM is healthy. Only
  temperature and fan use the hot ladder
- **D-state / zombie highlighting**, new-process highlight, load trend arrow
- **Per-metric severity ladders** — iowait alarms at 10% (not the generic
  70%), PSI stalls at 20%, load normalized per core
- Display-width correct (CJK/emoji names occupy their true two cells)
- Responsive layout: whole top-bar columns drop rather than clipping mid-word;
  sidebar auto-hides on narrow terminals
- Nine themes, config hot-reload, light-terminal friendly

</details>

## Architecture

```
src/
├── main.rs, cli.rs, config.rs   # entrypoint, CLI, TOML config + hot-reload
├── plugins/                     # 29 stat plugins behind one Plugin trait
├── stats/                       # collection loop, alerts, learned baselines
├── outputs/                     # stdout / JSON / CSV formatters
├── api/                         # axum REST API, history rings, web assets
├── exports/                     # CSV / StatsD / InfluxDB
└── tui/                         # ratatui dashboard, graphs, layout, themes
bench/benchmark.sh               # reproducible comparison (just bench)
contrib/                         # systemd + launchd units, prometheus config
docs/                            # screenshots, where the code comes from
```

Every surface draws from the same JSON snapshot, which is why the TUI, web
console, API, fleet view and replay all work on local, remote, and recorded
data.

## Status

Version 0.1, before a first release: there are no prebuilt binaries yet, and the
JSON and the API may still change. `--server` listens on every interface and has
no password unless you give it one, so read
[Exposing the server safely](#exposing-the-server-safely) before you start it.

## Credits

Ferrisight owes its shape to [Glances](https://github.com/nicolargo/glances)
by Nicolas Hennion, and its terminal craft to the examples set by
[htop](https://htop.dev), [btop](https://github.com/aristocratos/btop) and
[bottom](https://github.com/ClementTsang/bottom).

Built by Alex Andonian and Kora, with coding agents.

## License

[LGPL-3.0-only](LICENSE), like Glances. Ferrisight was written with the Glances
source open and contains translated code, so it carries the same license.
[Where this code comes from](docs/PROVENANCE.md) says which parts, and what is
new. The LGPL builds on the GPL, whose text is in [LICENSE-GPL](LICENSE-GPL).
