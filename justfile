# ferrisight task runner — `just --list` shows everything.

# Default recipe: list available commands.
default:
    @just --list

# Build and install ferrisight to ~/.cargo/bin (the one command to rule them all).
install:
    cargo install --path . --locked

# Release build only (binary lands in target/release/ferrisight).
build:
    cargo build --release

# Full CI-equivalent gate: format check, clippy with warnings denied, tests.
ci:
    cargo fmt --check
    cargo clippy --all-targets -- -D warnings
    cargo test --all-targets
    node tests/chart.test.js

# Run the test suite.
test:
    cargo test --lib

# Auto-format the codebase.
fmt:
    cargo fmt

# Launch the interactive TUI dashboard (debug build for fast iteration).
run:
    cargo run

# Launch the TUI from the release build.
tui: build
    ./target/release/ferrisight

# REST API server + web UI on the given port (default 61208, glances-compatible).
server port="61208": build
    ./target/release/ferrisight --server --port {{port}}

# Headless daemon: API only, lazy collection, minimal overhead.
daemon port="61208": build
    ./target/release/ferrisight --daemon --port {{port}}

# Fleet grid over comma-separated HOST:PORT targets, e.g. `just fleet server1:61208,mac2:61208`.
fleet targets: build
    ./target/release/ferrisight --fleet {{targets}}

# Attach the full TUI to one remote server (HOST:PORT).
client target: build
    ./target/release/ferrisight --client {{target}}

# Replay a black-box dump (written with the `W` key) through the full TUI.
replay file: build
    ./target/release/ferrisight --replay {{file}}

# One-line health summary (what you'd put in a tmux status bar).
brief:
    @cargo run --release --quiet -- --brief

# Health check with monitoring exit codes: 0 ok, 1 strained, 2 critical.
check:
    @cargo run --release --quiet -- --check

# Stream NDJSON snapshots every 2s (agent/pipeline primitive).
watch:
    cargo run --release --quiet -- --stdout-json --watch --time 2

# Reproducible monitor comparison (server mode). Add --tui for TUI mode.
# Measures whatever monitors are installed; see bench/benchmark.sh.
bench *args:
    ./bench/benchmark.sh {{args}}

# Same, in TUI mode (each monitor gets a real pty via bench/onpty.py).
bench-tui *args:
    ./bench/benchmark.sh --tui {{args}}

# Remove build artifacts.
clean:
    cargo clean

# Audit the dependency tree: licenses, advisories, bans, sources.
# Needs `cargo install cargo-deny --locked`; CI runs the same checks.
audit:
    cargo deny check licenses advisories bans sources

# Regenerate the man page from the clap definition (commit the result).
man:
    cargo run -q --example gen-man
    @MANWIDTH=90 man --warnings -l contrib/ferrisight.1 >/dev/null

# Install the man page for the current user.
install-man: man
    install -Dm644 contrib/ferrisight.1 ~/.local/share/man/man1/ferrisight.1
    @echo "installed — try: man ferrisight"

# Test the web chart engine's maths (needs node; no npm dependencies).
test-js:
    node tests/chart.test.js
