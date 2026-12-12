"""Check terminal input and cleanup in the examples.

Build eaw_width, ratatui_alt_screen, ratatui_inline, and async_screen first:
python3 examples/tests/query_lifecycle_pty.py
"""

import fcntl
import os
from pathlib import Path
import pty
import select
import struct
import subprocess
import termios
import time


ROOT = Path(__file__).resolve().parents[2]
MODE_2048_SET = b"\x1b[?2048h"


class Example:
    def __init__(self, name):
        self.master, self.slave = pty.openpty()
        fcntl.ioctl(self.slave, termios.TIOCSWINSZ, struct.pack("HHHH", 24, 80, 640, 384))
        self.process = subprocess.Popen(
            [str(ROOT / "target/debug/examples" / name)],
            stdin=self.slave,
            stdout=self.slave,
            stderr=self.slave,
            env={**os.environ, "TERM": "xterm-256color"},
        )
        self.output = bytearray()

    def until(self, text):
        deadline = time.monotonic() + 3
        while text not in self.output:
            remaining = deadline - time.monotonic()
            if remaining <= 0 or self.process.poll() is not None:
                raise AssertionError(f"Missing {text!r}: {bytes(self.output)!r}")
            ready, _, _ = select.select([self.master], [], [], remaining)
            if ready:
                self.output.extend(os.read(self.master, 65536))

    def finish(self):
        self.process.wait(timeout=3)
        while select.select([self.master], [], [], 0)[0]:
            self.output.extend(os.read(self.master, 65536))
        if self.process.returncode:
            raise AssertionError(f"Exit {self.process.returncode}: {bytes(self.output)!r}")

    def assert_input_drained(self):
        attrs = termios.tcgetattr(self.slave)
        attrs[3] &= ~(termios.ICANON | termios.ECHO)
        attrs[6][termios.VMIN] = 0
        attrs[6][termios.VTIME] = 0
        termios.tcsetattr(self.slave, termios.TCSANOW, attrs)
        remaining = os.read(self.slave, 65536)
        if remaining:
            raise AssertionError(f"Terminal replies remain unread: {remaining!r}")

    def close(self):
        if self.process.poll() is None:
            self.process.terminate()
            self.process.wait(timeout=3)
        os.close(self.master)
        os.close(self.slave)


width = Example("eaw_width")
try:
    width.until(b"\x1b[c")
    os.write(width.master, b"\x1b[1;3R\x1b[?2048;2$y\x1b[?1;2c")
    width.finish()
    if b"East Asian ambiguous width: 2" not in width.output:
        raise AssertionError(f"Width was not reported: {bytes(width.output)!r}")
    if MODE_2048_SET in width.output:
        raise AssertionError("The one-shot width example enabled in-band resize")
finally:
    width.close()

inline = Example("ratatui_inline")
try:
    inline.until(b"\x1b[6n")
    os.write(inline.master, b"\x1b[2;1R")
    inline.until(b"\x1b[16t")
    os.write(inline.master, b"q")
    time.sleep(0.1)
    if inline.process.poll() is not None:
        raise AssertionError("The inline example exited before the cell size reply")
    os.write(inline.master, b"\x1b[6;16;8t")
    inline.finish()
    inline.assert_input_drained()
finally:
    inline.close()

inline_size = Example("ratatui_inline")
try:
    inline_size.until(b"\x1b[6n")
    os.write(inline_size.master, b"\x1b[2;1R")
    inline_size.until(b"\x1b[16t")
    os.write(inline_size.master, b"\x1b[6;16;8t")
    inline_size.until(b"8x16")
    os.write(inline_size.master, b"q")
    inline_size.finish()
finally:
    inline_size.close()

toggle = Example("ratatui_alt_screen")
try:
    toggle.until(b"\x1b[6n")
    os.write(toggle.master, b"\x1b[2;1R")
    toggle.until(b"Inline")
    os.write(toggle.master, b"aq")
    toggle.finish()
    if b"Fullscreen" not in toggle.output:
        raise AssertionError(f"Toggle did not reach fullscreen: {bytes(toggle.output)!r}")
finally:
    toggle.close()

async_screen = Example("async_screen")
try:
    async_screen.until(b"\x1b[c")
    os.write(async_screen.master, b"q")
    time.sleep(0.1)
    if async_screen.process.poll() is not None:
        raise AssertionError("The async example exited before the capability reply")
    os.write(async_screen.master, b"\x1b[?2048;2$y\x1b[?1;2c")
    async_screen.finish()
    async_screen.assert_input_drained()
    if MODE_2048_SET in async_screen.output:
        raise AssertionError("The async example adopted capabilities while exiting")
finally:
    async_screen.close()

silent = Example("async_screen")
try:
    silent.until(b"\x1b[c")
    os.write(silent.master, b"q")
    silent.finish()
finally:
    silent.close()

print("Verified terminal replies and cleanup in the examples.")
