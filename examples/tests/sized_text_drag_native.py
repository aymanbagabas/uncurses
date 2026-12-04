"""Replay sized_text_drag --dump through Kitty's native terminal parser."""

import re
import sys

from kitty.fast_data_types import Screen


def require(condition, detail):
    if not condition:
        raise AssertionError(detail)


class Child:
    """Collect the replies that the terminal writes to the application."""

    def __init__(self):
        self.replies = b""

    def write(self, data):
        self.replies += bytes(data)

    def __getattr__(self, name):
        return lambda *args, **kwargs: None


def feed(screen, data):
    while data:
        count = screen.test_commit_write_buffer(data, screen.test_create_write_buffer())
        require(count > 0, "native parser made no progress")
        data = data[count:]
        screen.test_parse_written_data()


def cells(screen, y):
    """Return one string per cell, with blank cells as spaces."""
    line = screen.line(y)
    return [line[x].replace("\0", " ") or " " for x in range(screen.columns)]


def text(screen, y):
    return "".join(cells(screen, y))


records = [line.rstrip("\n").split("\t") for line in sys.stdin]
stages = [name for name, _ in records]
require(stages == ["query", "start", "moved", "covered", "margin"], stages)
frames = {name: bytes.fromhex(encoded) for name, encoded in records}

# The query reports support, keeps other text, and ends at column zero.
for row in (2, 23):
    child = Child()
    screen = Screen(child, 24, 80, 100, 8, 16, 0, child)
    feed(screen, b"\x1b[%d;6Hab\x1b[%d;8H" % (row + 1, row + 1))
    feed(screen, frames["query"])
    reports = re.findall(rb"\x1b\[(\d+);(\d+)R", child.replies)
    columns = [int(x) - 1 for _, x in reports]
    require(columns == [0, 2, 4], ("cursor reports", row, child.replies))
    # The last row scrolls by one row to fit the two-row blank.
    text_row = row if row < 23 else row - 1
    require(text(screen, text_row).rstrip() == "     ab", ("row text", row, text(screen, text_row)))
    require((screen.cursor.x, screen.cursor.y) == (0, text_row), ("cursor", row, screen.cursor.x, screen.cursor.y))
    require(all(text(screen, y).strip() == "" for y in range(24) if y != text_row), "probe residue")
    # Kitty writes multicell text as OSC 66, so this finds sized blanks too.
    sized = [y for y in range(24) if "\x1b]66;" in screen.line(y).as_ansi()]
    require(sized == [], ("sized probe residue", row, sized))

# Frames replay in order on one screen, as the renderer wrote them.
screen = Screen(None, 24, 80, 100, 8, 16)
for name, at, covered in [
    ("start", (4, 5), False),
    ("moved", (20, 8), False),
    ("covered", (20, 8), True),
    ("margin", (72, 8), False),
]:
    feed(screen, frames[name])
    x, y = at
    sized = [y2 for y2 in range(24) if "Drag" in screen.line(y2).as_ansi()]
    if covered:
        require(sized == [], (name, "covered text must not draw", sized))
        require(cells(screen, y + 1)[x + 1 : x + 4] == ["b", "o", "x"], (name, text(screen, y + 1)))
    else:
        require(sized == [y], (name, "one block at its row", sized))
        require("s=2;Drag" in screen.line(y).as_ansi(), (name, screen.line(y).as_ansi()))
        # Kitty reports the cells after the top-left cell of a block as empty.
        top = [screen.line(y)[x2] for x2 in range(x, x + 8)]
        lower = [screen.line(y + 1)[x2] for x2 in range(x, x + 8)]
        require(top[0] not in ("", "\0") and top[1:] == [""] * 7, (name, top))
        require(lower == [""] * 8, (name, lower))
    if x + 8 < 80:
        require(cells(screen, y)[x + 8] == "<", (name, "marker after the block", text(screen, y)))
    require(text(screen, 0).startswith("Sized text: Full"), (name, text(screen, 0)))

print("Verified: support query, draw, move, cover, and right-margin frames.")
