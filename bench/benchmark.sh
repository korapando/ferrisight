#!/usr/bin/env bash
#
# benchmark.sh — compare system monitors' own resource usage, fairly.
#
# Runs each monitor it can find at the SAME refresh interval for the same
# window, samples them from /proc, and prints a markdown table you can paste
# into a README.
#
# Two things this gets right that a naive benchmark doesn't:
#
#   1. CPU is a DELTA over the window, read from /proc/<pid>/stat
#      (utime+stime+cutime+cstime — reaped children count, so a monitor that
#      forks helpers like nvidia-smi or smartctl can't hide work). `ps %CPU`
#      reports a lifetime average instead, which flatters whichever process
#      started earliest.
#   2. TUI monitors get a real, correctly sized pty (bench/onpty.py), so they
#      do the work they'd normally do. No tmux server is started or touched.
#
# Usage:
#   ./bench/benchmark.sh                 # server mode, 60s, polled
#   ./bench/benchmark.sh --tui           # TUI mode (in a pty of its own)
#   ./bench/benchmark.sh --idle          # server mode with NO client polling
#   ./bench/benchmark.sh --duration 120  # longer window
#   ./bench/benchmark.sh --interval 3    # refresh interval for every monitor
#
# Server mode polls every monitor's API on a fixed cadence during the window,
# because both ferrisight and glances collect LAZILY when nothing is watching:
# an unpolled server measures warm-up, not steady state, and reports a
# meaningless near-zero. Use --idle to measure that unwatched case on purpose.
#
# Requirements: cargo (ferrisight is built from source), /proc, python3.
# Optional: glances, btop, btm (bottom), htop — whichever are installed are
# included in TUI mode.

set -euo pipefail

DURATION=60
INTERVAL=3
MODE=server
POLL=1
POLL_EVERY=5

while [[ $# -gt 0 ]]; do
    case "$1" in
        --duration) DURATION="$2"; shift 2 ;;
        --interval) INTERVAL="$2"; shift 2 ;;
        --tui)      MODE=tui; shift ;;
        --server)   MODE=server; shift ;;
        --idle)     MODE=server; POLL=0; shift ;;
        -h|--help)  grep '^#' "$0" | sed 's/^# \?//'; exit 0 ;;
        *) echo "unknown arg: $1" >&2; exit 1 ;;
    esac
done

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
BINARY="$ROOT/target/release/ferrisight"
COLS=200
ROWS=50
FERRISIGHT_PORT=16120
GLANCES_PORT=16121

# PIDs we started, so cleanup never touches anything else on the machine.
declare -a OWNED_PIDS=()
declare -a NAMES=()
declare -a PIDS=()

cleanup() {
    for pid in "${OWNED_PIDS[@]:-}"; do
        [[ -n "$pid" ]] && kill "$pid" 2>/dev/null || true
    done
    wait 2>/dev/null || true
}
trap cleanup EXIT INT TERM

# --- sampling ---------------------------------------------------------------

# Total CPU ticks charged to a pid, including reaped children.
cpu_ticks() {
    local pid=$1 stat
    stat=$(cat "/proc/$pid/stat" 2>/dev/null) || { echo 0; return; }
    # Fields after the parenthesized comm: utime=12 stime=13 cutime=14 cstime=15
    # (1-indexed within the post-comm remainder: 11..14 zero-indexed).
    awk '{ s=index($0, ") "); rest=substr($0, s+2);
           n=split(rest, f, " "); print f[12]+f[13]+f[14]+f[15] }' <<<"$stat"
}

# Resident set size in KB.
rss_kb() { awk '/^VmRSS:/ {print $2}' "/proc/$1/status" 2>/dev/null || echo 0; }

# Descendant pids (a monitor may fork helpers that hold their own RSS).
tree_rss_kb() {
    local pid=$1 total
    total=$(rss_kb "$pid")
    for child in $(pgrep -P "$pid" 2>/dev/null || true); do
        total=$(( total + $(tree_rss_kb "$child") ))
    done
    echo "$total"
}

# --- launching --------------------------------------------------------------

start_bg() {          # start_bg <name> <command...>
    local name=$1; shift
    "$@" >/dev/null 2>&1 &
    local pid=$!
    OWNED_PIDS+=("$pid")
    NAMES+=("$name")
    PIDS+=("$pid")
}

# Run a TUI monitor under a properly sized pty, without involving tmux.
# bench/onpty.py forks the program; the pid we want is the child, not the
# launcher. (`script` would do the fork but leaves the pty unsized, which
# btop refuses to start on.)
start_tui() {         # start_tui <name> <command line>
    local name=$1 cmd=$2
    COLUMNS=$COLS LINES=$ROWS python3 "$ROOT/bench/onpty.py" "$COLS" "$ROWS" \
        /bin/sh -c "exec $cmd" >/dev/null 2>&1 &
    local script_pid=$!
    OWNED_PIDS+=("$script_pid")
    # `script` forks the program asynchronously; how long that takes varies
    # per monitor, so poll for the child rather than assuming 2s is enough.
    # A monitor that never appears (crashed on startup, no pty support) is
    # reported as missing instead of aborting the whole run.
    local child=""
    for _ in $(seq 1 20); do
        child="$(pgrep -P "$script_pid" 2>/dev/null | head -1 || true)"
        [[ -n "$child" ]] && break
        sleep 0.25
    done
    if [[ -z "$child" ]]; then
        if kill -0 "$script_pid" 2>/dev/null; then
            child=$script_pid          # no fork visible; measure the wrapper
        else
            echo "  skipping $name: exited immediately under a pty" >&2
            return 0
        fi
    fi
    NAMES+=("$name")
    PIDS+=("$child")
}

# Poll each server's aggregate endpoint so both are actually collecting.
# Without this, lazy collection makes an idle server look free.
start_poller() {
    (
        while :; do
            curl -s -o /dev/null --max-time 4 \
                "http://127.0.0.1:$FERRISIGHT_PORT/api/4/all" || true
            if command -v glances >/dev/null; then
                curl -s -o /dev/null --max-time 4 \
                    "http://127.0.0.1:$GLANCES_PORT/api/4/all" || true
            fi
            sleep "$POLL_EVERY"
        done
    ) &
    OWNED_PIDS+=("$!")
}

echo "building ferrisight (release)…"
( cd "$ROOT" && cargo build --release --quiet )

echo "mode: $MODE · interval: ${INTERVAL}s · window: ${DURATION}s"
echo

if [[ "$MODE" == server ]]; then
    start_bg "ferrisight" "$BINARY" --server --port "$FERRISIGHT_PORT" --time "$INTERVAL"
    if command -v glances >/dev/null; then
        # `-w` (webserver) is the REST-serving mode the poller talks to.
        # `-s` is the XML-RPC client/server mode: it ignores HTTP requests, so
        # glances would collect nothing and score a meaningless 0%.
        start_bg "glances" glances -w -p "$GLANCES_PORT" -t "$INTERVAL" --quiet
    fi
else
    start_tui "ferrisight" "$BINARY --time $INTERVAL"
    # Same binary, same window, only the plugin set differs: htop and bottom
    # don't collect GPU, containers, SMART, sockets or PSI, so the default
    # row is not a like-for-like comparison and this one is.
    start_tui "ferrisight --lean" "$BINARY --lean --time $INTERVAL"
    command -v glances >/dev/null && start_tui "glances" "glances -t $INTERVAL"
    command -v btop    >/dev/null && start_tui "btop"    "btop --update $((INTERVAL * 1000))"
    command -v btm     >/dev/null && start_tui "bottom"  "btm --rate ${INTERVAL}s"
    command -v htop    >/dev/null && start_tui "htop"    "htop -d $((INTERVAL * 10))"
fi

# Let every monitor finish starting up before the window opens; startup cost
# is a separate question from steady-state cost.
sleep 5

if [[ "$MODE" == server ]]; then
    # Fail loudly rather than publishing a number for a server that never
    # answered: a monitor that isn't serving isn't collecting either.
    for probe in "ferrisight:$FERRISIGHT_PORT" "glances:$GLANCES_PORT"; do
        name=${probe%%:*}; port=${probe##*:}
        [[ "$name" == glances ]] && ! command -v glances >/dev/null && continue
        if ! curl -sf -o /dev/null --max-time 5 "http://127.0.0.1:$port/api/4/all"; then
            echo "WARNING: $name is not answering on port $port — its numbers will be meaningless" >&2
        fi
    done
fi

# In --idle mode, also wait out ferrisight's wind-down to lazy collection
# (it keeps collecting for 30s after the last request). Measuring across
# that transition reports the average of "working" and "idle" — the first
# run of this script scored ferrisight 2.48% idle for exactly that reason,
# when its steady-state idle is an order of magnitude lower.
if [[ "$MODE" == server && "$POLL" == 0 ]]; then
    # NOTE: the liveness probe above stamps the activity clock, so this wait
    # must come AFTER it. Probing last put ~30s of full-rate collection
    # inside the measurement window and reported 1.8% for a server that
    # actually idles at 0.03%.
    echo "waiting 40s for lazy collection to engage before measuring…"
    sleep 40
fi
if [[ "$MODE" == server && "$POLL" == 1 ]]; then
    start_poller
    echo "polling both servers every ${POLL_EVERY}s (use --idle to measure unwatched)"
    sleep 2
fi

declare -a T0=()
for pid in "${PIDS[@]}"; do T0+=("$(cpu_ticks "$pid")"); done
START=$(date +%s.%N)

# Sample RSS through the window and keep the mean, so a one-off allocation
# spike doesn't define the number.
declare -a RSS_SUM=() RSS_MAX=()
for _ in "${PIDS[@]}"; do RSS_SUM+=(0); RSS_MAX+=(0); done
samples=0
end=$(( $(date +%s) + DURATION ))
while [[ $(date +%s) -lt $end ]]; do
    sleep 2
    for i in "${!PIDS[@]}"; do
        kb=$(tree_rss_kb "${PIDS[$i]}")
        RSS_SUM[$i]=$(( ${RSS_SUM[$i]} + kb ))
        (( kb > ${RSS_MAX[$i]} )) && RSS_MAX[$i]=$kb
    done
    samples=$(( samples + 1 ))
done

ELAPSED=$(echo "$(date +%s.%N) - $START" | bc)
HZ=$(getconf CLK_TCK)

printf '| Monitor | CPU%% of one core | RSS (mean) | RSS (peak) |\n'
printf '|---------|-----------------|------------|------------|\n'
for i in "${!PIDS[@]}"; do
    pid=${PIDS[$i]}
    t1=$(cpu_ticks "$pid")
    if [[ "$t1" == 0 && "${T0[$i]}" == 0 ]]; then
        printf '| %s | (exited) | — | — |\n' "${NAMES[$i]}"
        continue
    fi
    # awk (doubles), not bc: `bc` applies `scale` at EVERY division, so
    # chained divisions truncated the result to whole percents (4.00, 5.00).
    cpu=$(awk -v a="$t1" -v b="${T0[$i]}" -v hz="$HZ" -v el="$ELAPSED" \
              'BEGIN { printf "%.2f", (a - b) / hz / el * 100 }')
    mean=$(awk -v s="${RSS_SUM[$i]}" -v n="$samples" \
              'BEGIN { printf "%.1f", s / n / 1024 }')
    peak=$(awk -v m="${RSS_MAX[$i]}" 'BEGIN { printf "%.1f", m / 1024 }')
    printf '| %s | %s%% | %s MB | %s MB |\n' "${NAMES[$i]}" "$cpu" "$mean" "$peak"
done

echo
if [[ "$MODE" == server ]]; then
    if [[ "$POLL" == 1 ]]; then
        echo "window ${ELAPSED%.*}s · polled every ${POLL_EVERY}s · CPU includes reaped children"
    else
        echo "window ${ELAPSED%.*}s · UNPOLLED (lazy collection; both servers mostly idle)"
    fi
else
    echo "window ${ELAPSED%.*}s · ${samples} RSS samples · CPU includes reaped children"
fi
echo "note: ferrisight runs its full plugin set (GPU, PSI, ports⇄process, alerts,"
echo "      flight recorder); the comparison is deliberately unfavourable to it."
