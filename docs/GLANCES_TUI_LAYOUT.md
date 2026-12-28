# The layout of the glances terminal UI

> Written from the glances v4.5.5 source (`outputs/glances_curses.py` and the plugins' `msg_curse` methods),
> Copyright Nicolas Hennion, LGPL-3.0-only. Ferrisight's terminal UI started from this layout.

## Screen Layout (3 regions + separator lines)

```
┌─────────────────────────────────────────────────────────────────────────────┐
│ HEADER: system (hostname/os) + ip + uptime                                    │ ← line 0-1
├─────────────────────────────────────────────────────────────────────────────┤ ← separator line
│ TOP BAR: quicklook | cpu | mem | swap | load                                 │ ← line 2-N
├─────────────────────────────────────────────────────────────────────────────┤ ← separator line
│ LEFT SIDEBAR              │ RIGHT SIDEBAR                                     │
│  network                  │  processcount                                     │
│  diskio                   │  processlist (fills remaining space)              │
│  fs                       │                                                    │
│  sensors                  │                                                    │
│  now (time)               │                                                    │
└─────────────────────────────────────────────────────────────────────────────┘
```

## Positioning System
- `space_between_column = 3` (horizontal gap between plugin blocks)
- `space_between_line = 2` (vertical gap between plugin blocks)
- Cursor-based: tracks `line`, `column`, `next_line`, `next_column`
- Separator lines: horizontal `─` chars across the full width

## Region 1: HEADER (lines 0-1)
```
 workstation  Linux 6.8.0  Uptime: 0:15:42
```
- `system` plugin: `{hostname} {os_name} {os_version}` (e.g. "workstation Linux 6.8.0")
- `uptime` plugin: `Uptime: {human_readable}` (e.g. "Uptime: 0:15:42")
- `ip` plugin: IP address (optional, shown if terminal width >= 100)
- Followed by a separator line

## Region 2: TOP BAR (line 2+)
Plugin order (left to right): `quicklook, cpu, percpu, mem, memswap, load`

### Quicklook
- CPU name + frequency on first line
- Then 3 bars (CPU, MEM, SWAP) rendered as `[████████░░░░] 45.2%`
- Bar width adapts to terminal width (max 48 chars)

### CPU (2 lines)
```
CPU     12.3%  idle  87.7%
user     5.2%  irq    0.0%  interrupts 1234
```
- Line 1: `CPU` (title, left-padded 8) + total % + idle %
- Line 2: user % + irq % + interrupts count
- Color: <50% green, <70% blue, <90% magenta, >=90% red

### MEM (3 lines)
```
MEM  10.2%  active  8.2G
total 80.0G  inactive 35.0G
used  8.2G  buffers 1.2G
```

### SWAP (2 lines)
```
SWAP   0.0%
total  0B
```

### LOAD (1 line)
```
LOAD  0.52  32core  1min: 0.52  5min: 0.51  15min: 0.58
```

## Region 3a: LEFT SIDEBAR
Plugin order (top to bottom): `network, diskio, fs, sensors, now`
Width: 23-34 chars (adapts to terminal)

### NETWORK (header + per-interface rows)
```
NETWORK     Rx/s   Tx/s
enp6s0      12.3Kb 45.6Kb
lo           0.0b   0.0b
wlp3s0       1.2Kb  0.8Kb
```

### DISK I/O (header + per-disk rows)
```
DISK I/O    Read/s  Write/s
nvme0n1     12.3Kb  45.6Kb
sda          0.0b    0.0b
```

### FILE SYS (header + per-mount rows)
```
FILE SYS      Used  Total
/             58.8%  3.6T
/boot/efi     0.6%   1.0G
```

### SENSORS (header + per-sensor rows)
```
SENSORS           value
edge               44°C
gigabyte_wmi:1     29°C
```

### NOW (current time)
```
2026-07-26 03:17:42
```

## Region 3b: RIGHT SIDEBAR
Plugin order: `processcount, processlist`

### PROCESSCOUNT (1-2 lines)
```
Tasks  342 (running 2, sleeping 280, thread 1200)
```

### PROCESSLIST (header + top-N processes, fills remaining space)
Header row:
```
CPU%    MEM%  VIRT  RES   PID USER        TIME+  NI  S  IOR/s  IOW/s
```
Column widths (from `layout_header`):
- cpu: `{:<6} ` (6 chars left-aligned + space)
- mem: `{:<5} ` (5 chars left-aligned + space)
- virt: `{:<5} ` (optional, shown if width > 102)
- res: `{:<5} ` (optional, shown if width > 102)
- pid: `{:>{width}} ` (right-aligned, width-adaptive)
- user: `{:<10} ` (10 chars left-aligned)
- time: `{:>8} ` (8 chars right-aligned)
- nice: `{:>3} ` (3 chars right-aligned)
- status: `{:>1} ` (1 char)
- ior: `{:>4} ` (optional)
- iow: `{:<4} ` (optional)
- command: `{} {}` (name + cmd)

Sample row:
```
 12.3   5.2  3.1G  466M  4980 user   0:01.23   0  S  0.0b   0.0b python
```

## Color Scheme (exact)
| Decoration   | Color              | Usage                              |
|-------------|---------------------|-------------------------------------|
| DEFAULT     | default (white)     | normal text                         |
| TITLE       | bold                | plugin titles (CPU, MEM, etc.)      |
| OK          | green               | values < 50%                        |
| OK_LOG      | green + bold        | log levels OK                       |
| CAREFUL     | blue                | values 50-70%                       |
| CAREFUL_LOG | blue + bold         | log levels CAREFUL                  |
| WARNING     | magenta + bold      | values 70-90%                       |
| WARNING_LOG | magenta + bold      | log levels WARNING                  |
| CRITICAL    | red + bold           | values >= 90%                       |
| CRITICAL_LOG| red + bold           | log levels CRITICAL                 |
| INFO        | blue                | info messages                       |
| SEPARATOR   | dim (dark gray)     | separator lines                    |
| FILTER      | cyan + bold          | filter indicator                   |
| SELECTED    | yellow + bold        | cursor-selected process row         |

## Keyboard Controls (exact, from `_hotkeys`)
| Key  | Action                                    |
|------|-------------------------------------------|
| q/Esc| Quit                                      |
| ENTER| Toggle process extended stats             |
| UP/DOWN| Move cursor in process list             |
| LEFT/RIGHT| Scroll process name / sort cycle    |
| a    | Sort by auto                              |
| c    | Sort by CPU%                              |
| m    | Sort by MEM%                              |
| p    | Sort by name                              |
| u    | Sort by username                          |
| i    | Sort by I/O                               |
| t    | Sort by CPU times                         |
| e    | Toggle process extended stats             |
| f    | Filter processes (regex input popup)      |
| x    | Clean critical logs                       |
| b    | Toggle bits/bytes                         |
| 1    | Disable/enable per-CPU stats              |
| 2    | Disable/enable left sidebar               |
| 3    | Disable/enable network stats              |
| 4    | Disable/enable disk I/O stats             |
| 5    | Disable/enable filesystem stats            |
| 6    | Disable/enable sensors                    |
| /    | Switch between process/quicklook          |
| D    | Enable/disable docker stats               |
| F5   | Reset min/max                             |
| h    | Help screen                               |
| TAB  | Cycle through views                       |
| G    | Generate graph                            |
| +    | Increase nice                             |
| -    | Decrease nice                             |
| k     | Kill process                              |
