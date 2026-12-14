---
title: "Color"
weight: 5
---

Color is part of a cell's [style]({{< relref "cells.md" >}}). You set the color
you want at full fidelity, and uncurses adapts it to what the terminal in front
of you can actually display. You never branch on terminal capability; you state
your intent, and the library does the downsampling.

## Three depths

A `Color` has three representations, and you mix them freely:

| Kind | Range | Example |
| --- | --- | --- |
| named | the 16 named ANSI colors | `Color::Green`, `Color::BrightBlue` |
| `Color::Indexed` | the 256-color xterm palette | `Color::Indexed(208)` |
| `Color::Rgb` | 24-bit true color | `Color::Rgb(255, 105, 180)` |

All three convert to RGB with `to_rgb`, so palette colors work with the true-color
helpers. `Color::hex` parses `rgb`, `rrggbb`, or `rrggbbaa`, with or without a
leading `#` (alpha is ignored, terminals have none), and `Color::hsl` builds a
color from hue, saturation, and lightness.

## Profiles and downsampling

A [`Profile`](/api/uncurses/color/enum.Profile.html) is the color capability of
an output stream. There are five, ordered from least to most capable:

```
Disabled  <  Ascii  <  Ansi  <  Ansi256  <  TrueColor
```

When a frame is rendered, every color is mapped through the active profile to the
best thing that profile can emit. You always specify the color you mean; the
profile decides how it comes out.

```mermaid
flowchart TB
  accTitle: Color profile conversion
  accDescr {
    TrueColor keeps the selected color.
    Ansi256 and Ansi select a nearby palette color.
    Ascii and Disabled remove color.
  }
  color["a color you set (Rgb / Indexed / named)"]
  color --> tc["TrueColor: the original color"]
  color --> a256["Ansi256: nearest palette index"]
  color --> ansi["Ansi: nearest of the 16 named colors"]
  color --> off["Ascii / Disabled: no color"]
```

`Ascii` drops color but keeps attributes like bold and underline; `Disabled`
drops styling entirely. That is the difference between a frame that is monochrome
but still has structure, and one that is plain text.

## Detection is a call you make

A [`Program`]({{< relref "program.md" >}}) picks an initial profile when you
call `init`. It starts from the environment, the same way other CLI tools decide
whether to emit color. `init` never probes the terminal on its own, so that
first answer is environment-only.

For terminal evidence, select `RGB` and `Tc` in `Probe::termcap`.
Write the probe, flush the writer, and record identified replies.
[`program.apply_defaults(&caps)?`](/api/uncurses/program/struct.Program.html#method.apply_defaults)
upgrades the profile to `TrueColor` from confirming termcap replies.
See [Querying the terminal]({{< relref "../guides/querying-the-terminal.md" >}}) for the procedure.
The initial environment estimate uses these conventions:

- Output that is not a TTY is `Disabled`, unless `TTY_FORCE` makes it follow TTY
  rules or `CLICOLOR_FORCE` or `FORCE_COLOR` forces color.
- For output that follows TTY rules, a nonempty `NO_COLOR` caps the profile
  at `Ascii`: color is off, but decoration may remain.
  `FORCE_COLOR` takes precedence over `NO_COLOR` and `CLICOLOR_FORCE`.
- `COLORTERM=truecolor`, `24bit`, `yes`, or `true` upgrades to `TrueColor`,
  except inside `screen`.
- `TERM=dumb` is `Disabled`; `*-256color`, `tmux*`, and `screen*` are `Ansi256`;
  `*-direct` and known true-color terminal names are `TrueColor`.
- `CLICOLOR` raises a non-dumb TTY to at least `Ansi`. `CLICOLOR_FORCE` raises
  the profile to at least `Ansi`, even for piped output. A nonempty
  `NO_COLOR` overrides `CLICOLOR_FORCE` only when output follows TTY rules.

`FORCE_COLOR` overrides non-TTY detection and sets a minimum profile:

| Value | Profile |
| --- | --- |
| `0` or `false` | `Disabled` |
| Empty string, `1`, or `true` | At least `Ansi` |
| `2` | At least `Ansi256` |
| `3` | `TrueColor` |
| Any other non-empty value | At least `Ansi` |

The profile is a render property, so it lives on the screen: read it with
`program.screen().color_profile()` and override it with
`program.screen_mut().set_color_profile(..)` when you want to force a level
regardless of the environment. `set_color_profile` cannot fail and writes
nothing; it only changes how the next frame is encoded.

{{< callout type="info" >}}
The record works the same in every loop: a `read_event` loop, the Ratatui
`UncursesBackend`, or the async `event_stream()`. Each loop passes its events to
`caps.record(&event)` and applies the record when the batch completes.
{{< /callout >}}

## Choosing a profile yourself

When you are not using a `Screen`, the
[`Encode`](/api/uncurses/text/trait.Encode.html) trait's `*_with` variants take a
profile directly, so the same painted [buffer]({{< relref "buffers.md" >}}) can
produce full-color escapes for the terminal and plain text for a snapshot test:

```rust
use uncurses::buffer::TextBuffer;
use uncurses::color::{Color, Profile};
use uncurses::style::Style;
use uncurses::text::{Encode, TextSurface};

let mut buffer = TextBuffer::new(6, 1);
buffer.set_str((0, 0), "hello", Style::new().fg(Color::Green));

let colored = buffer.display().to_string(); // TrueColor by default
let plain = buffer.display_with(Profile::Disabled).to_string(); // no escapes
```

This is the basis of the [offscreen rendering]({{< relref
"../guides/offscreen-rendering.md" >}}) guide: compose once, emit at whatever
color level the destination needs.
