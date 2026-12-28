#!/usr/bin/env python3
"""Run a command on a pty of a fixed size, discarding its output.

`script(1)` hands a program a pty but never sets that pty's window size, so a
monitor that asks the kernel how big its terminal is refuses to start —
btop exits with "Failed to get size of terminal!" and drops out of the
benchmark entirely. Setting TIOCSWINSZ before the exec fixes that, and costs
one less external dependency than `script`.

Usage: onpty.py <cols> <rows> <command> [args...]
(Named onpty, not pty: a file called pty.py shadows the stdlib module it uses.)
"""

import fcntl
import os
import struct
import sys
import termios


def main() -> int:
    if len(sys.argv) < 4:
        print(__doc__, file=sys.stderr)
        return 2
    cols, rows, cmd = int(sys.argv[1]), int(sys.argv[2]), sys.argv[3:]

    master, slave = os.openpty()
    # Size the pty BEFORE the child exists, so there is no window in which it
    # can query an unsized terminal.
    fcntl.ioctl(master, termios.TIOCSWINSZ, struct.pack("HHHH", rows, cols, 0, 0))

    pid = os.fork()
    if pid == 0:
        os.setsid()
        fcntl.ioctl(slave, termios.TIOCSCTTY, 0)
        for fd in (0, 1, 2):
            os.dup2(slave, fd)
        if slave > 2:
            os.close(slave)
        os.close(master)
        os.execvp(cmd[0], cmd)
        os._exit(127)  # unreachable unless execvp fails

    os.close(slave)
    # Drain: a full pty buffer would block the monitor on write and we would
    # be benchmarking backpressure instead of collection. ONPTY_ECHO=1 copies
    # the stream on to stdout instead of dropping it, for eyeballing what a
    # monitor actually drew.
    echo = os.environ.get("ONPTY_ECHO") == "1"
    try:
        while True:
            chunk = os.read(master, 65536)
            if not chunk:
                break
            if echo:
                os.write(1, chunk)
    except OSError:
        pass
    _, status = os.waitpid(pid, 0)
    return os.waitstatus_to_exitcode(status)


if __name__ == "__main__":
    sys.exit(main())
