#!/usr/bin/env python3
"""Render a ferrisight TUI frame to HTML, for reproducible screenshots.

Why this exists: the README needs pictures of the TUI, and the obvious ways
to get them are bad. Photographing a real terminal captures whatever machine
took the photo: its name, its addresses, its command lines. And a TUI cannot
simply be piped to a file: it never exits, and it paints by moving the cursor around rather
than by emitting lines in order.

So: run the TUI on a pty with `--redact`, interpret the escape sequences it
writes into a grid of styled cells, and emit that grid as HTML. Screenshot
the HTML with a headless browser and the result is faithful, anonymous, and
regenerable by anyone with the repo.

    ./contrib/tui-shot.py --out /tmp/tui.html --seconds 8
    ./contrib/tui-shot.py --out /tmp/graph.html --keys B --seconds 10
    google-chrome --headless --screenshot=tui.png --window-size=1700,1000 /tmp/tui.html

Only the subset ratatui emits is implemented: cursor positioning, erase,
SGR colors (16 / 256 / truecolor) and the bold-dim-italic-underline-reverse
attributes.
"""

from __future__ import annotations

import argparse
import fcntl
import html
import os
import re
import select
import struct
import sys
import termios
import time

# xterm's first 16, which is what a terminal's "red" actually looks like.
BASE16 = [
    "#000000", "#cd3131", "#0dbc79", "#e5e510", "#2472c8", "#bc3fbc", "#11a8cd", "#e5e5e5",
    "#666666", "#f14c4c", "#23d18b", "#f5f543", "#3b8eea", "#d670d6", "#29b8db", "#ffffff",
]
DEFAULT_FG = "#dfe4e7"
DEFAULT_BG = "#08090b"


def xterm256(n: int) -> str:
    if n < 16:
        return BASE16[n]
    if n < 232:
        n -= 16
        levels = [0, 95, 135, 175, 215, 255]
        return "#%02x%02x%02x" % (levels[n // 36], levels[(n // 6) % 6], levels[n % 6])
    grey = 8 + (n - 232) * 10
    return "#%02x%02x%02x" % (grey, grey, grey)


class Cell:
    __slots__ = ("ch", "fg", "bg", "bold", "dim", "italic", "underline")

    def __init__(self) -> None:
        self.ch = " "
        self.fg = None
        self.bg = None
        self.bold = self.dim = self.italic = self.underline = False

    def style(self) -> tuple:
        return (self.fg, self.bg, self.bold, self.dim, self.italic, self.underline)


class Screen:
    """A grid of cells, painted by ANSI escape sequences."""

    def __init__(self, cols: int, rows: int) -> None:
        self.cols, self.rows = cols, rows
        self.grid = [[Cell() for _ in range(cols)] for _ in range(rows)]
        self.x = self.y = 0
        self.reset_style()

    def reset_style(self) -> None:
        self.fg = self.bg = None
        self.bold = self.dim = self.italic = self.underline = self.reverse = False

    def put(self, ch: str) -> None:
        if self.y >= self.rows or self.x >= self.cols:
            return
        cell = self.grid[self.y][self.x]
        cell.ch = ch
        fg, bg = self.fg, self.bg
        if self.reverse:
            fg, bg = bg or DEFAULT_BG, fg or DEFAULT_FG
        cell.fg, cell.bg = fg, bg
        cell.bold, cell.dim = self.bold, self.dim
        cell.italic, cell.underline = self.italic, self.underline
        self.x += 1

    def erase_line(self, mode: int) -> None:
        if self.y >= self.rows:
            return
        span = range(self.x, self.cols) if mode == 0 else (
            range(0, self.x + 1) if mode == 1 else range(0, self.cols))
        for x in span:
            self.grid[self.y][x] = Cell()

    def erase_display(self, mode: int) -> None:
        rows = range(self.y, self.rows) if mode == 0 else (
            range(0, self.y + 1) if mode == 1 else range(0, self.rows))
        for y in rows:
            self.grid[y] = [Cell() for _ in range(self.cols)]

    def sgr(self, params: list[int]) -> None:
        i = 0
        if not params:
            params = [0]
        while i < len(params):
            p = params[i]
            if p == 0:
                self.reset_style()
            elif p == 1:
                self.bold = True
            elif p == 2:
                self.dim = True
            elif p == 3:
                self.italic = True
            elif p == 4:
                self.underline = True
            elif p == 7:
                self.reverse = True
            elif p == 22:
                self.bold = self.dim = False
            elif p == 23:
                self.italic = False
            elif p == 24:
                self.underline = False
            elif p == 27:
                self.reverse = False
            elif 30 <= p <= 37:
                self.fg = BASE16[p - 30]
            elif p == 39:
                self.fg = None
            elif 40 <= p <= 47:
                self.bg = BASE16[p - 40]
            elif p == 49:
                self.bg = None
            elif 90 <= p <= 97:
                self.fg = BASE16[p - 90 + 8]
            elif 100 <= p <= 107:
                self.bg = BASE16[p - 100 + 8]
            elif p in (38, 48):
                target = "fg" if p == 38 else "bg"
                if i + 1 < len(params) and params[i + 1] == 5 and i + 2 < len(params):
                    setattr(self, target, xterm256(params[i + 2]))
                    i += 2
                elif i + 1 < len(params) and params[i + 1] == 2 and i + 4 < len(params):
                    setattr(self, target, "#%02x%02x%02x" % tuple(params[i + 2:i + 5]))
                    i += 4
            i += 1

    CSI = re.compile(r"\x1b\[([0-9;?]*)([A-Za-z])")

    def feed(self, data: str) -> None:
        i = 0
        while i < len(data):
            ch = data[i]
            if ch == "\x1b":
                # OSC (window title) runs to BEL or ST; skip it whole.
                if data.startswith("\x1b]", i):
                    end = data.find("\x07", i)
                    st = data.find("\x1b\\", i)
                    end = min(x for x in (end, st) if x != -1) if (end != -1 or st != -1) else -1
                    i = len(data) if end == -1 else end + 1
                    continue
                m = self.CSI.match(data, i)
                if not m:
                    i += 2  # an escape we don't model (charset selection, etc.)
                    continue
                raw, cmd = m.group(1), m.group(2)
                nums = [int(n) for n in raw.split(";") if n.isdigit()]
                if cmd == "H" or cmd == "f":
                    self.y = (nums[0] - 1) if nums else 0
                    self.x = (nums[1] - 1) if len(nums) > 1 else 0
                elif cmd == "A":
                    self.y = max(0, self.y - (nums[0] if nums else 1))
                elif cmd == "B":
                    self.y = min(self.rows - 1, self.y + (nums[0] if nums else 1))
                elif cmd == "C":
                    self.x = min(self.cols - 1, self.x + (nums[0] if nums else 1))
                elif cmd == "D":
                    self.x = max(0, self.x - (nums[0] if nums else 1))
                elif cmd == "G":
                    self.x = (nums[0] - 1) if nums else 0
                elif cmd == "K":
                    self.erase_line(nums[0] if nums else 0)
                elif cmd == "J":
                    self.erase_display(nums[0] if nums else 0)
                elif cmd == "m":
                    self.sgr(nums if raw else [])
                elif cmd == "h" and raw == "?1049":
                    # The alternate screen starts blank; what the shell showed
                    # before (a startup log line) must not shine through.
                    self.erase_display(2)
                i = m.end()
                continue
            if ch == "\n":
                self.y = min(self.rows - 1, self.y + 1)
            elif ch == "\r":
                self.x = 0
            elif ch == "\b":
                self.x = max(0, self.x - 1)
            elif ch == "\t":
                self.x = min(self.cols - 1, (self.x // 8 + 1) * 8)
            elif ch >= " " or ch == " ":
                self.put(ch)
            i += 1

    def to_html(self, title: str) -> str:
        lines = []
        for row in self.grid:
            parts, run, style = [], [], None
            for cell in row:
                if cell.style() != style and run:
                    parts.append(self._span(run, style))
                    run = []
                style = cell.style()
                run.append(cell.ch)
            if run:
                parts.append(self._span(run, style))
            lines.append("".join(parts).rstrip() or "&nbsp;")
        body = "\n".join(lines)
        return f"""<!DOCTYPE html>
<html><head><meta charset="utf-8"><title>{html.escape(title)}</title>
<style>
  html, body {{ margin: 0; background: {DEFAULT_BG}; }}
  pre {{
    margin: 0; padding: 18px 20px; color: {DEFAULT_FG};
    background: {DEFAULT_BG};
    font: 400 13px/1.32 "JetBrains Mono","DejaVu Sans Mono","Liberation Mono",monospace;
    font-variant-ligatures: none; white-space: pre; display: inline-block;
  }}
  b {{ font-weight: 700; }} i {{ font-style: italic; }} u {{ text-decoration: underline; }}
</style></head><body><pre>{body}</pre></body></html>
"""

    @staticmethod
    def _span(chars: list[str], style: tuple) -> str:
        fg, bg, bold, dim, italic, underline = style
        text = html.escape("".join(chars))
        css = []
        if fg:
            css.append(f"color:{fg}")
        if bg:
            css.append(f"background:{bg}")
        if dim:
            css.append("opacity:.62")
        if bold:
            css.append("font-weight:700")
        if italic:
            css.append("font-style:italic")
        if underline:
            css.append("text-decoration:underline")
        return f'<span style="{";".join(css)}">{text}</span>' if css else text


def capture(cmd: list[str], cols: int, rows: int, seconds: float, keys: list[str]) -> str:
    """Run `cmd` on a sized pty, optionally send keystrokes, return its output."""
    master, slave = os.openpty()
    fcntl.ioctl(master, termios.TIOCSWINSZ, struct.pack("HHHH", rows, cols, 0, 0))
    pid = os.fork()
    if pid == 0:
        os.setsid()
        fcntl.ioctl(slave, termios.TIOCSCTTY, 0)
        for fd in (0, 1, 2):
            os.dup2(slave, fd)
        os.close(master)
        os.execvp(cmd[0], cmd)
        os._exit(127)
    os.close(slave)

    out, deadline = [], time.time() + seconds
    # Keys go in after the first frames have landed, spaced out so each has a
    # tick to take effect.
    key_at = [deadline - seconds * 0.45 + i * 0.6 for i in range(len(keys))]
    sent = 0
    while time.time() < deadline:
        if sent < len(keys) and time.time() >= key_at[sent]:
            os.write(master, keys[sent].encode())
            sent += 1
        r, _, _ = select.select([master], [], [], 0.2)
        if r:
            try:
                chunk = os.read(master, 65536)
            except OSError:
                break
            if not chunk:
                break
            out.append(chunk.decode("utf-8", "replace"))
    os.kill(pid, 15)
    # Close first: macOS holds a process until its terminal has been read or is gone.
    os.close(master)
    os.waitpid(pid, 0)
    return "".join(out)


def main() -> int:
    ap = argparse.ArgumentParser(description=__doc__)
    ap.add_argument("--out", required=True, help="HTML file to write")
    ap.add_argument("--cols", type=int, default=200)
    ap.add_argument("--rows", type=int, default=50)
    ap.add_argument("--seconds", type=float, default=8.0)
    ap.add_argument("--keys", default="", help="keystrokes to send, e.g. 'B' or 'Bl'")
    ap.add_argument("--title", default="ferrisight")
    ap.add_argument("--no-redact", action="store_true",
                    help="capture unredacted (never do this for a committed image)")
    ap.add_argument("cmd", nargs=argparse.REMAINDER,
                    help="command after --, default: ./target/release/ferrisight")
    args = ap.parse_args()

    cmd = [c for c in args.cmd if c != "--"] or ["./target/release/ferrisight"]
    if not args.no_redact and "--redact" not in cmd:
        cmd.append("--redact")
    cmd += ["--time", "2"]

    stream = capture(cmd, args.cols, args.rows, args.seconds, list(args.keys))
    if not stream:
        print("no output captured — did the command start?", file=sys.stderr)
        return 1
    screen = Screen(args.cols, args.rows)
    screen.feed(stream)
    with open(args.out, "w") as fh:
        fh.write(screen.to_html(args.title))
    print(f"wrote {args.out} ({len(stream)} bytes of pty output)")
    return 0


if __name__ == "__main__":
    sys.exit(main())
