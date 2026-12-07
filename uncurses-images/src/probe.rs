use std::io::{self, Write};

use uncurses::ansi::ctrl::REQUEST_PRIMARY_DA;
use uncurses::ansi::winop::{
    REQUEST_CELL_PIXEL_SIZE, REQUEST_WINDOW_PIXEL_SIZE, op, write_window_op,
};
use uncurses::color::Profile;
use uncurses::event::Event;
use uncurses::layout::Size;
use uncurses::terminal::{Env, Winsize};
use uncurses::text::WidthPolicy;

const DEFAULT_CELL_PIXELS: (u16, u16) = (8, 16);

/// Selected queries for image sizing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Probe {
    /// Request the cell size and the window size in pixels and cells.
    pub cell_pixels: bool,
    size: Winsize,
    color_profile: Profile,
    width_policy: WidthPolicy,
}

impl Probe {
    /// Select queries and capture the output settings for the destination.
    ///
    /// `size` is the current window size, such as
    /// `program.get_window_size()?`. The returned [`Capabilities`] start from
    /// it, so a window size in pixels gives a cell-size estimate before any
    /// reply. Set `cell_pixels` to `false` to omit the size queries.
    ///
    /// `profile` and `policy` are the color profile and text-width policy of
    /// the image destination, such as `screen.color_profile()` and
    /// `screen.width_policy()`. This probe does not retain `env`.
    pub fn new(_env: &dyn Env, size: Winsize, profile: Profile, policy: WidthPolicy) -> Self {
        Self {
            cell_pixels: true,
            size,
            color_profile: profile,
            width_policy: policy,
        }
    }

    /// Write the selected queries and return capabilities with the initial
    /// cell-size estimate.
    ///
    /// If `terminator` is `true`, append one Primary DA request. This method
    /// does not flush the writer or change the probe.
    pub fn query_capabilities<W: Write>(
        &self,
        writer: &mut W,
        terminator: bool,
    ) -> io::Result<Capabilities> {
        if self.cell_pixels {
            writer.write_all(REQUEST_CELL_PIXEL_SIZE)?;
            writer.write_all(REQUEST_WINDOW_PIXEL_SIZE)?;
            write_window_op(writer, op::REQUEST_TEXT_AREA_SIZE, &[])?;
        }
        if terminator {
            writer.write_all(REQUEST_PRIMARY_DA)?;
        }

        let mut caps = Capabilities {
            color_profile: self.color_profile,
            width_policy: self.width_policy,
            ..Capabilities::default()
        };
        caps.record(&Event::Resize(self.size));
        Ok(caps)
    }
}

/// Image sizing and output settings from terminal replies.
///
/// The application owns query completion. The color profile and width policy
/// come from [`Probe::new`]. A default record uses true color, the default
/// width policy, and an 8-by-16 cell-size estimate.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Capabilities {
    cell_pixels: Option<Size>,
    window_pixels: Option<Size>,
    window_cells: Option<Size>,
    winsize: Option<Winsize>,
    color_profile: Profile,
    width_policy: WidthPolicy,
}

impl Capabilities {
    /// Record a reply, including updates after the query deadline.
    ///
    /// A nonzero cell-size report replaces the estimate. Window-size replies
    /// and [`Event::Resize`] update the window dimensions.
    pub fn record(&mut self, event: &Event) {
        match event {
            Event::CellPixelSize(size) => self.cell_pixels = nonzero(*size).or(self.cell_pixels),
            Event::WindowPixelSize(size) => self.window_pixels = nonzero(*size),
            Event::WindowCellSize(size) => self.window_cells = nonzero(*size),
            Event::Resize(size) => {
                self.winsize = Some(*size);
                self.window_pixels = nonzero(Size::new(size.xpixel, size.ypixel));
                self.window_cells = nonzero(Size::new(size.col, size.row));
            }
            _ => {}
        }
    }

    /// The cell size in pixels.
    ///
    /// A cell-size report takes priority. Otherwise, window dimensions give
    /// the size, with the latest `Winsize` estimate as a fallback. When no
    /// size is known, this returns 8 by 16 pixels.
    pub fn cell_pixels(&self) -> Size {
        self.cell_pixels
            .or_else(|| {
                let (pixels, cells) = (self.window_pixels?, self.window_cells?);
                Winsize {
                    col: cells.width,
                    row: cells.height,
                    xpixel: pixels.width,
                    ypixel: pixels.height,
                }
                .estimated_cell_pixel_size()
            })
            .or_else(|| self.winsize?.estimated_cell_pixel_size())
            .unwrap_or(DEFAULT_CELL_PIXELS.into())
    }

    /// The color profile of the image destination.
    pub fn color_profile(&self) -> Profile {
        self.color_profile
    }

    /// Set the color profile of the image destination.
    pub fn set_color_profile(&mut self, profile: Profile) {
        self.color_profile = profile;
    }

    /// The text-width policy of the image destination.
    pub fn width_policy(&self) -> WidthPolicy {
        self.width_policy
    }

    /// Set the text-width policy of the image destination.
    pub fn set_width_policy(&mut self, policy: WidthPolicy) {
        self.width_policy = policy;
    }
}

fn nonzero(size: Size) -> Option<Size> {
    (size.width > 0 && size.height > 0).then_some(size)
}

#[cfg(test)]
mod tests {
    use super::*;
    use uncurses::terminal::EnvList;

    #[test]
    fn query_uses_the_initial_window_size_and_output_policy() {
        let env = EnvList::default();
        let profile = Profile::Ansi256;
        let policy = WidthPolicy::new(uncurses::text::WidthMode::Grapheme, true);
        let size = Winsize {
            row: 24,
            col: 80,
            xpixel: 800,
            ypixel: 480,
        };
        let probe = Probe::new(&env, size, profile, policy);
        let mut output = Vec::new();
        let caps = probe.query_capabilities(&mut output, true).unwrap();

        assert_eq!(caps.color_profile(), profile);
        assert_eq!(caps.width_policy(), policy);
        assert_eq!(caps.cell_pixels(), (10, 20).into());
        assert!(output.ends_with(REQUEST_PRIMARY_DA));
    }

    #[test]
    fn cell_size_reply_replaces_the_window_estimate() {
        let probe = Probe::new(
            &EnvList::default(),
            Winsize {
                row: 24,
                col: 80,
                xpixel: 800,
                ypixel: 480,
            },
            Profile::TrueColor,
            WidthPolicy::default(),
        );
        let mut caps = probe.query_capabilities(&mut Vec::new(), false).unwrap();
        caps.record(&Event::CellPixelSize((8, 16).into()));
        assert_eq!(caps.cell_pixels(), (8, 16).into());
    }
}
