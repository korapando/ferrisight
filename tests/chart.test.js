#!/usr/bin/env node
// Tests for the chart engine's maths (src/api/static/chart.js).
//
// The Rust side only asserts that the file is served and that the pages load
// it — it cannot check whether an axis is labelled correctly. The two things
// most worth testing here are invisible in a screenshot:
//
//   · the tick algorithm, which decides whether "the line went up" is
//     readable as a number;
//   · the gap threshold, which decides whether a break in collection shows as
//     a gap or gets bridged with a straight line that is not data.
//
// Run with `just test-js` (or `node tests/chart.test.js`). No dependencies and
// no build step, consistent with the rest of the web UI: the engine is loaded
// into a minimal DOM shim rather than a headless browser, because everything
// under test is pure.

const fs = require("fs");
const path = require("path");
const vm = require("vm");

/* ── the smallest DOM the engine needs to load ────────────────────── */
const noopElement = () => ({
  setAttribute() {},
  appendChild() {},
  removeChild() {},
  remove() {},
  querySelectorAll: () => [],
  classList: { add() {}, remove() {}, toggle() {} },
  style: {},
  textContent: "",
  childNodes: [],
  clientWidth: 240,
});

const sandbox = {
  window: {},
  document: {
    head: noopElement(),
    createElement: noopElement,
    createElementNS: noopElement,
  },
  ResizeObserver: class {
    observe() {}
    disconnect() {}
  },
  WeakMap,
  Math,
  Date,
  JSON,
  console,
};
sandbox.globalThis = sandbox;

const source = fs.readFileSync(
  path.join(__dirname, "..", "src", "api", "static", "chart.js"),
  "utf8",
);
vm.createContext(sandbox);
vm.runInContext(source, sandbox);

const FS = sandbox.window.FSChart;
if (!FS || !FS.util) {
  console.error("chart.js did not publish FSChart.util — nothing to test");
  process.exit(1);
}
const { niceNum, ticksFor, agoLabel, gapThreshold, nearestIndex, axisLabel } = FS.util;

/* ── a test harness in twelve lines ───────────────────────────────── */
let failures = 0;
let count = 0;
function check(name, fn) {
  count++;
  try {
    fn();
  } catch (e) {
    failures++;
    console.error(`  FAIL  ${name}\n        ${e.message}`);
  }
}
function eq(actual, expected, note = "") {
  const a = JSON.stringify(actual);
  const b = JSON.stringify(expected);
  if (a !== b) throw new Error(`expected ${b}, got ${a}${note ? ` (${note})` : ""}`);
}
function ok(cond, msg) {
  if (!cond) throw new Error(msg);
}

/* ── ticks ────────────────────────────────────────────────────────── */
check("the tick step is a 1/2/5 multiple and spacing is even", () => {
  // The convention is that the *step* is 1/2/5 × 10ⁿ and ticks are multiples
  // of it — so 0, 0.2, 0.4 … is a good axis even though 0.4 is not itself a
  // 1/2/5 value. What must never happen is an uneven or awkward step.
  for (const max of [1, 7, 42, 97, 350, 1024, 123456, 1e9]) {
    const { ticks } = ticksFor(max, 5);
    ok(ticks.length >= 2, `max ${max} produced ${ticks.length} ticks`);
    const step = ticks[1] - ticks[0];
    const mantissa = step / Math.pow(10, Math.floor(Math.log10(step)));
    ok(
      [1, 2, 5, 10].some(m => Math.abs(mantissa - m) < 1e-9),
      `step ${step} (from max ${max}) is not a 1/2/5 multiple`,
    );
    for (let i = 1; i < ticks.length; i++) {
      ok(
        Math.abs(ticks[i] - ticks[i - 1] - step) < step * 1e-9,
        `uneven spacing at ${ticks[i]} (max ${max})`,
      );
    }
  }
});

check("ticks start at zero and cover the data", () => {
  for (const max of [3, 55, 97.4, 8192]) {
    const { ticks } = ticksFor(max, 5);
    eq(ticks[0], 0, "an axis that does not start at zero exaggerates change");
    ok(
      ticks[ticks.length - 1] >= max,
      `top tick ${ticks[ticks.length - 1]} is below the data's max ${max}`,
    );
  }
});

check("a percent axis is exactly 0–100, not 0–120", () => {
  // The top tick must be 100 — a percent chart whose axis runs to 120 makes a
  // saturated CPU look like it has headroom. (0/20/…/100 rather than
  // 0/25/…/100 because 25 is not a 1/2/5 step; this is what d3 does too.)
  const { ticks } = ticksFor(100, 5);
  eq(ticks, [0, 20, 40, 60, 80, 100]);
});

check("nice ceilings round up, never down", () => {
  ok(niceNum(97, false) >= 97, "a ceiling below the data would clip the line");
  ok(niceNum(0.4, false) >= 0.4);
  eq(niceNum(0, false), 1, "an empty series still needs a scale");
  eq(niceNum(-5, false), 1, "a negative range must not produce a negative axis");
});

/* ── units ────────────────────────────────────────────────────────── */
check("axis labels carry their unit", () => {
  eq(axisLabel(50, "percent"), "50%");
  eq(axisLabel(37.5, "temp"), "38°");
  ok(axisLabel(1048576, "rate").endsWith("/s"), "a rate axis must say per second");
  ok(axisLabel(1048576, "bytes") === "1M", `got ${axisLabel(1048576, "bytes")}`);
});

check("byte scaling is binary, matching every other tool", () => {
  eq(axisLabel(1024, "bytes"), "1K");
  eq(axisLabel(1024 * 1024 * 1024, "bytes"), "1G");
  // 1000 bytes is not a kilobyte here.
  ok(axisLabel(1000, "bytes") !== "1K", "1000 B must not round to 1K");
});

/* ── time ─────────────────────────────────────────────────────────── */
check("elapsed labels read as time ago", () => {
  eq(agoLabel(0), "now");
  eq(agoLabel(45), "-45s");
  eq(agoLabel(600), "-10m");
  // Minutes stay minutes up to 90, so a 1h range reads -60m/-45m/-30m rather
  // than mixing units across one axis; past that it switches to hours.
  eq(agoLabel(3600), "-60m");
  eq(agoLabel(5400), "-1h30");
  eq(agoLabel(10800), "-3h");
});

/* ── the gap threshold ────────────────────────────────────────────── */
check("evenly spaced samples are never treated as gapped", () => {
  const t = Array.from({ length: 50 }, (_, i) => 1000 + i * 3);
  const threshold = gapThreshold(t);
  ok(threshold > 3, `threshold ${threshold} would break a continuous 3s series`);
});

check("a real collection gap exceeds the threshold", () => {
  // 3s cadence, then nothing for two minutes (a server idling unwatched).
  const t = [];
  for (let i = 0; i < 40; i++) t.push(1000 + i * 3);
  t.push(t[t.length - 1] + 120);
  const threshold = gapThreshold(t);
  const lastStep = t[t.length - 1] - t[t.length - 2];
  ok(lastStep > threshold, `a 120s hole (threshold ${threshold}) must read as a gap`);
});

check("too few samples to judge means no gaps claimed", () => {
  ok(gapThreshold([5]) === Infinity, "one sample cannot imply a cadence");
  ok(gapThreshold([]) === Infinity);
});

/* ── cursor lookup ────────────────────────────────────────────────── */
check("the cursor snaps to the nearest sample in time", () => {
  const t = [10, 20, 30, 40, 50];
  eq(nearestIndex(t, 10), 0);
  eq(nearestIndex(t, 31), 2);
  eq(nearestIndex(t, 39), 3);
  eq(nearestIndex(t, 99), 4, "past the end clamps to the last sample");
  eq(nearestIndex(t, -5), 0, "before the start clamps to the first");
  // Exactly between two samples: either is defensible, but it must be one of
  // them and it must be stable.
  const mid = nearestIndex(t, 25);
  ok(mid === 1 || mid === 2, `got ${mid}`);
  eq(nearestIndex(t, 25), mid, "the same input must give the same answer");
});

check("an empty series has no nearest sample", () => {
  eq(nearestIndex([], 10), -1);
});

/* ── result ───────────────────────────────────────────────────────── */
if (failures) {
  console.error(`\n${failures} of ${count} chart checks FAILED`);
  process.exit(1);
}
console.log(`chart.js: ${count} checks passed`);
