//! Ferrisight — a cross-platform system monitor written in Rust.
//!
//! A port of [glances](https://github.com/nicolargo/glances) v4.5.5, under the
//! same license, LGPL-3.0-only (see `docs/PROVENANCE.md`). This is
//! the library crate; the `ferrisight` binary lives in [`main`][crate::main].
//!
//! ## Modules
//! - [`plugins`] — the [`Plugin`][plugins::Plugin] trait, the
//!   [`PluginRegistry`], and the core stat-gathering plugins.
//! - [`stats`] — aggregate snapshot collection ([`stats::collect_all`]), the
//!   periodic [`stats::Collector`], and the [`stats::History`] ring buffer.
//! - [`cli`] — the clap-derived command-line interface.
//! - [`outputs`] — formatted-stdout / JSON / CSV backends
//!   ([`outputs::format_stdout`], [`outputs::format_json`],
//!   [`outputs::format_csv`]).
//! - [`exports`] — stream each snapshot to an external sink
//!   (CSV file, StatsD, InfluxDB line protocol) via the
//!   [`exports::Exporter`] trait.
//! - [`api`] — the axum REST API server mirroring glances' v4 `/api/4/*` surface
//!   ([`api::ApiServer`]).
//! - [`tui`] — the ratatui + crossterm interactive dashboard.
//! - [`config`] — optional TOML configuration file
//!   ([`config::Config`]); CLI flags override config values.

// Exact float comparison is a bug smell in production and completely normal in
// a test asserting a computed value. Measured: every `float_cmp` finding in
// this crate is an `assert_eq!`, so scoping the lint to non-test code keeps its
// signal instead of teaching everyone to ignore it.
#![cfg_attr(test, allow(clippy::float_cmp))]
// Production code does not unwrap: there is no `unwrap()` and no `panic!`
// outside tests, and these two lints keep it that way. A monitor that people
// run as root across a fleet should degrade, not abort. Tests unwrap freely —
// there, a panic is how a failure is reported.
#![cfg_attr(not(test), deny(clippy::unwrap_used))]
#![cfg_attr(not(test), deny(clippy::panic))]
// A monitor reads the machine; it has no business hand-rolling memory safety.
// It cannot be zero-unsafe — reading CPU ticks on macOS, statvfs, sysconf,
// clearing errno around getpriority and terminating a process on Windows are
// all FFI — but each of those calls is a documented libc, mach or Win32
// sequence. Denying globally means every one of them is a deliberate,
// annotated exception rather than something that blends in.
#![deny(unsafe_code)]
// `missing_docs` is deliberately NOT enabled, which is worth writing down so
// it reads as a decision rather than an oversight.
//
// Measured: it reports 136 items, and 93 of them are struct fields. The
// convention here is already to document the surprise and stay quiet about the
// obvious — `AlertEvent::level` says "2 = warning, 3 = critical" while
// `AlertEvent::hostname` says nothing, and `ProcInfo` documents which fields
// are in bytes and which can read zero and why, while leaving `pid` alone. The
// lint cannot tell those apart. Turning it on would mean writing "the
// quicklook area" above `quicklook: Rect` ninety-odd times, which does not
// make the docs better; it makes them longer, and it teaches everyone that doc
// comments are a formality to be satisfied.
//
// Public types, functions and methods are documented; fields are where they
// need it.

pub mod api;
pub mod cli;
pub mod config;
pub mod exports;
pub mod outputs;
pub mod plugins;
pub mod redact;
pub mod stats;
pub mod tui;

pub use plugins::{Plugin, PluginRegistry};
pub use stats::{
    Collector, History, collect_all, collect_all_daemon, refresh_system, refresh_system_cpu_only,
};
