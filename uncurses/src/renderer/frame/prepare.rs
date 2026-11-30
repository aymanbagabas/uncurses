//! Pre-diff setup phase.
//!
//! Erases obsolete placements, initializes the current buffer, reacts to resizes (including
//! the inline-shrink partial clear), and dispatches the force-clear /
//! scroll-detection branch before the per-row diff runs.

use std::io;

const SCROLL_OPTIMIZE_MIN_TOUCHED_LINES: usize = 2;
const SCROLL_OPTIMIZE_TOUCHED_DIVISOR: usize = 8;

use crate::renderer::Renderer;
use crate::renderer::buffer::RenderBuffer;
use crate::renderer::hash::hash_line;
use crate::renderer::scroll;

impl Renderer {
    /// Run the pre-diff phase. Returns whether the surface size
    /// changed this frame so [`Renderer::finalize_frame`] knows
    /// whether to snap the cursor back to the inline bottom-left.
    pub(in crate::renderer) fn prepare_frame<const PLACEMENTS: bool>(
        &mut self,
        out: &mut Vec<u8>,
        new_buf: &mut RenderBuffer,
        width: u16,
        height: u16,
    ) -> io::Result<bool> {
        self.resolve_unknown_pen(out);
        let has_placements = PLACEMENTS && self.placements.is_some();
        if has_placements {
            self.erase_placements(out, crate::layout::Size::new(width, height))?;
        }
        // Initialize current buffer if needed. Diff against the empty
        // buffer naturally — no need to force a full clear; the
        // transform pass will emit each non-blank cell.
        if self.cur_buf.is_none() {
            self.cur_buf = Some(RenderBuffer::new(width, height));
        }

        // Handle resize. We don't force a full clear here — instead we
        // invalidate the line hashes (so scroll detection starts fresh)
        // and, when shrinking inline at the same width, emit a partial
        // clear at the first removed row to wipe any orphan rows the
        // surface used to occupy. After the normal transform pass an
        // inline resize also snaps the cursor back to the bottom-left
        // of the new surface so subsequent inline output starts in the
        // right place.
        let prev_width = self.last_width;
        let prev_height = self.last_height;
        let protected = has_placements && self.protected_rows.iter().any(|&row| row);
        let resized = width != prev_width || height != prev_height;
        let inline_partial_clear =
            resized && !self.fullscreen && width == prev_width && height < prev_height;
        if inline_partial_clear && !self.force_clear && !protected {
            self.reset_pen(out)?;
            // Use the previous geometry while the first removed row fits.
            let current = self.cur_buf.take().unwrap();
            let result = self.move_to_keeping_pen(out, &current, height, 0);
            self.cur_buf = Some(current);
            result?;
            self.clear_to_bottom(out)?;
        }
        if resized {
            if let Some(ref mut cb) = self.cur_buf {
                cb.resize(width, height);
            }
            self.old_hashes.clear();
            self.new_hashes.clear();
        }
        if width != self.tabs.width() {
            self.tabs.resize(width);
        }
        self.last_width = width;
        self.last_height = height;

        if has_placements {
            if protected {
                self.invalid_rows.resize(height as usize, false);
            } else {
                self.invalid_rows.clear();
            }
        }
        if resized && !self.fullscreen && height < prev_height && protected {
            self.reset_pen(out)?;
            for row in height..prev_height {
                self.move_to_between_frames(
                    out,
                    crate::layout::Size::new(width, prev_height),
                    row,
                    0,
                )?;
                out.extend_from_slice(b"\x1b[2K");
            }
            self.move_to_between_frames(
                out,
                crate::layout::Size::new(width, prev_height),
                height.saturating_sub(1),
                0,
            )?;
        }
        if self.force_clear {
            if protected {
                self.invalid_rows.fill(true);
                new_buf.touch_all();
                self.old_hashes.clear();
                self.new_hashes.clear();
            } else {
                self.clear_update(out, new_buf)?;
                if has_placements {
                    self.invalid_rows.fill(false);
                }
            }
            self.force_clear = false;
        } else if !protected && self.scroll_optimize && self.sync_output && self.fullscreen {
            let touched_lines = new_buf.touched_lines().count();
            let sparse_threshold = SCROLL_OPTIMIZE_MIN_TOUCHED_LINES
                .max(height as usize / SCROLL_OPTIMIZE_TOUCHED_DIVISOR);
            // Sparse updates are cheaper to redraw directly; scroll detection
            // needs row hashing and matching work that only pays off once enough
            // rows changed to make moving regions competitive.
            if touched_lines > sparse_threshold {
                self.compute_hashes(new_buf);
                self.update_hashmap(new_buf, height as usize);
                self.scroll_optimize(out, new_buf)?;
            }
        }

        // Establish the inline band before an opaque placement can occupy its last row.
        if protected && !self.fullscreen && height > 0 && (resized || self.cur.y.is_none()) {
            self.move_to_between_frames(
                out,
                crate::layout::Size::new(width, height),
                height - 1,
                0,
            )?;
        }

        Ok(resized)
    }

    /// Force-clear preface for the post-clear pipeline.
    ///
    /// Emits the screen-erase, syncs cur_buf to the resulting blank
    /// state, invalidates the scroll-detection hashes, and marks
    /// every row of `new_buf` as touched so the unconditional
    /// transform pass that runs after this method repaints the
    /// whole frame.
    fn clear_update(&mut self, out: &mut Vec<u8>, new_buf: &mut RenderBuffer) -> io::Result<()> {
        if !self.fullscreen {
            // Inline: never wipe scrollback above the surface. Walk
            // back to (0,0) of the surface and erase from there down.
            self.clear_below(out, new_buf, 0)?;
        } else {
            self.clear_screen(out)?;
        }

        // Force the post-clear transform pass to repaint every row.
        // Without this the touched gate would skip rows the caller
        // hadn't explicitly written this frame, leaving them blank
        // on screen after the ED even when new_buf carries content
        // for them.
        new_buf.touch_all();

        Ok(())
    }

    /// Compute content hashes for each line. When both hash arrays
    /// already span `height`, only rehash rows the buffer marked as
    /// touched (rehashing both old and new from their respective
    /// buffers). Otherwise reallocate and rehash everything.
    fn compute_hashes(&mut self, new_buf: &RenderBuffer) {
        let height = new_buf.height() as usize;
        let Some(cur_buf) = self.cur_buf.as_ref() else {
            return;
        };

        let cached = self.old_hashes.len() == height && self.new_hashes.len() == height;
        if !cached {
            self.old_hashes.resize(height, 0);
            self.new_hashes.resize(height, 0);
        }

        for y in 0..height {
            // Skip rows the new buffer reports as untouched: their
            // cached hashes from the previous compute_hashes call are
            // still good enough for scroll matching. A stale value
            // can only suppress one scroll opportunity (the row would
            // be redrawn directly) — never corrupts output. First-time
            // sizing falls through to rehash every row.
            if cached && new_buf.touched(y as u16).is_none() {
                continue;
            }
            if let Some(line) = cur_buf.line(y as u16) {
                self.old_hashes[y] = hash_line(line);
            }
            if let Some(line) = new_buf.line(y as u16) {
                self.new_hashes[y] = hash_line(line);
            }
        }
    }

    /// Scroll optimization pass — delegates to the scroll-apply
    /// module once the per-row mapping has enough entries to cover
    /// the surface.
    fn scroll_optimize(&mut self, out: &mut Vec<u8>, new_buf: &mut RenderBuffer) -> io::Result<()> {
        let height = self.last_height as usize;
        if self.oldnum.len() < height {
            return Ok(());
        }

        scroll::apply::apply_scrolls(out, self, new_buf)
    }
}
