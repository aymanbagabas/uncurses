"""Replay images_auto --dump through Kitty's native parser and check each protocol stream.

    cargo run -p examples --example images_auto -- --dump |
      kitty +runpy 'import runpy; runpy.run_path(
        "examples/tests/images_auto_native.py", run_name="__main__")'
"""

import sys

from kitty.fast_data_types import Screen


def require(condition, detail):
    if not condition:
        raise AssertionError(detail)


def feed(screen, pending):
    while pending:
        count = screen.test_commit_write_buffer(pending, screen.test_create_write_buffer())
        require(count > 0, "native parser made no progress")
        pending = pending[count:]
        screen.test_parse_written_data()


records = [record.rstrip("\n").split("\t") for record in sys.stdin]
protocols = ["KittyPlaceholders", "Kitty", "Iterm2", "Sixel", "Symbols"]
stages = ["shown", "unchanged", "dialog", "moved", "redrawn", "resumed", "removed"]
require([name for name, _ in records] == [
    f"{protocol} {stage}" for protocol in protocols for stage in stages
], "unexpected dump stages")
uploads = ("shown", "resumed")
drawn = ("shown", "dialog", "moved", "redrawn", "resumed")

for index, protocol in enumerate(protocols):
    screen = Screen(None, 12, 40, 100, 8, 16)
    for stage, (_, encoded) in zip(stages, records[index * 7:index * 7 + 7]):
        payload = bytes.fromhex(encoded)
        if stage == "unchanged":
            require(not payload, (protocol, "unchanged frame emitted bytes"))
        if protocol != "Sixel":
            # Kitty has no Sixel parser and logs each Sixel image as an error.
            feed(screen, payload)
        if protocol in ("KittyPlaceholders", "Kitty"):
            require((b"a=t," in payload) == (stage in uploads), (protocol, stage, "upload reuse"))
            require((b"d=I," in payload) == (stage == "removed"), (protocol, stage, "data deletion"))
            origin = 18 if stage in ("moved", "redrawn", "resumed") else 2
            screen.update_only_line_graphics_data()
            layers = screen.grman.update_layers(0, -1, 1, 2 / 40, 2 / 12, 40, 12, 8, 16)
            visible = set()
            for layer in layers:
                if protocol == "Kitty":
                    require(layer["z_index"] < -(1 << 30),
                            (stage, "image must stay below cells with a background", layer["z_index"]))
                rect = layer["dest_rect"]
                left = round((rect["left"] + 1) * 20)
                top = round((1 - rect["top"]) * 6)
                right = round((rect["right"] + 1) * 20)
                bottom = round((1 - rect["bottom"]) * 6)
                visible.update((x, y) for y in range(top, bottom) for x in range(left, right))
            expected = set() if stage == "removed" else {
                (x, y) for y in range(3, 7) for x in range(origin, origin + 12)
            }
            if stage == "dialog" and protocol == "KittyPlaceholders":
                # Dialog cells replace the placeholder cells below them.
                expected -= {(x, y) for y in range(4, 6) for x in range(origin + 2, origin + 10)}
            require(visible == expected, (protocol, stage, sorted(visible ^ expected)))
            require(screen.grman.image_count == (stage != "removed"), (protocol, stage, "resource leak"))
            if stage == "dialog":
                text = "".join(screen.line(4)[x] for x in range(origin + 2, origin + 10))
                require(text == " Dialog ", (protocol, "dialog text", text))
        elif protocol in ("Iterm2", "Sixel"):
            marker = b"\x1b]1337;File=" if protocol == "Iterm2" else b"\x1bP"
            require((marker in payload) == (stage in drawn), (protocol, stage, "raster output"))
            if stage == "dialog":
                # The renderer writes covering cells after the image, so the
                # text replaces the pixels below it.
                require(payload.rfind(b" Dialog ") > payload.find(marker),
                        (protocol, "dialog text before the image"))
            if stage in ("moved", "removed"):
                require(b"\x1b7\x1b[12X" in payload, (protocol, stage, "old area not erased"))
        else:
            require(screen.grman.image_count == 0, (protocol, stage, "unexpected image resource"))

print("Verified 35 automatic image frames, including Kitty geometry, reuse, and cleanup.")
