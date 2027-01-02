//! Overlay vertical and horizontal scrollbars drawn inside a [`Frame`].
//!
//! Shown only on axes where the document's extent exceeds the viewport: thin and quiet while
//! idle, wider with a subtle track while hovered or dragged. No child Win32 controls, zero
//! allocations, and zero extra cost when content fits the window.

use crate::host_frame::mix;

use super::{theme, Color, Frame, Rect, Size, Viewport};

// Metrics at 96 dpi (scrollbars follow monitor DPI, not content zoom).
const HIT_W: i32 = 14;
const TRACK_W: i32 = 12;
const THIN: i32 = 5;
const THICK: i32 = 9;
const INSET: i32 = 2;
const PAD: i32 = 4;
const MIN_THUMB: i32 = 28;
const MIN_WINDOW: i32 = 80;
/// Space kept clear at top-right when floating buttons (Fill/Fit, Pin, Shield) live in content.
const TOP_OVERLAY_CLEAR: i32 = 36;

/// Which scrollbar axis.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Axis {
    Vertical,
    Horizontal,
}

/// Which part of a scrollbar a point landed on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Part {
    Thumb,
    Track,
}

/// Hit-test result for a content point.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Hit {
    pub axis: Axis,
    pub part: Part,
}

/// Active scrollbar drag state: keeps original grab anchor so dragging never drifts.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Drag {
    pub axis: Axis,
    grab: i32,
    start_scroll: i32,
    travel: i32,
    max_scroll: i32,
}

impl Drag {
    /// Scroll offset along [`Self::axis`] for content point (`x`, `y`).
    pub fn scroll_at(&self, x: i32, y: i32) -> (Axis, i32) {
        let pos = match self.axis {
            Axis::Vertical => y,
            Axis::Horizontal => x,
        };
        let delta_px = i64::from(pos) - i64::from(self.grab);
        let delta_scroll = if self.travel <= 0 {
            0
        } else {
            (delta_px * i64::from(self.max_scroll)) / i64::from(self.travel)
        };
        let next = (i64::from(self.start_scroll) + delta_scroll).clamp(0, i64::from(self.max_scroll)) as i32;
        (self.axis, next)
    }
}

/// Geometry of one axis's scrollbar, empty when `hit.w == 0`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Bar {
    hit: Rect,
    track_start: i32,
    track_len: i32,
    thumb_start: i32,
    thumb_len: i32,
    max_scroll: i32,
}

impl Bar {
    fn present(&self) -> bool {
        self.hit.w > 0 && self.hit.h > 0
    }

    fn travel(&self) -> i32 {
        (self.track_len - self.thumb_len).max(0)
    }

    fn contains(&self, x: i32, y: i32) -> bool {
        self.present() && x >= self.hit.x && x < self.hit.right() && y >= self.hit.y && y < self.hit.bottom()
    }
}

/// Both overlay scrollbars as last placed in the viewport.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Scrollbars {
    v: Bar,
    h: Bar,
    hit_w: i32,
}

fn thumb_span(viewport_len: i32, extent_len: i32, scroll: i32, track_start: i32, track_len: i32, min_thumb: i32) -> Option<(i32, i32, i32)> {
    let max_scroll = extent_len.saturating_sub(viewport_len);
    if max_scroll <= 0 || viewport_len <= 0 || extent_len <= 0 || track_len < min_thumb + 8 {
        return None;
    }
    let thumb_len = ((i64::from(track_len) * i64::from(viewport_len)) / i64::from(extent_len))
        .clamp(i64::from(min_thumb), i64::from(track_len)) as i32;
    let travel = (track_len - thumb_len).max(0);
    let clamped = scroll.clamp(0, max_scroll);
    let off = if travel == 0 {
        0
    } else {
        ((i64::from(clamped) * i64::from(travel) + i64::from(max_scroll) / 2) / i64::from(max_scroll)) as i32
    };
    Some((track_start + off, thumb_len, max_scroll))
}

fn scroll_for(off: i32, travel: i32, max_scroll: i32) -> i32 {
    if travel <= 0 || max_scroll <= 0 {
        return 0;
    }
    ((i64::from(off.clamp(0, travel)) * i64::from(max_scroll) + i64::from(travel) / 2) / i64::from(travel))
        .clamp(0, i64::from(max_scroll)) as i32
}

impl Scrollbars {
    /// Places scrollbars for `vp` and `extent`. `top_right_busy` clears floating top-right
    /// buttons when the window has no custom title bar; `bottom` stops above a sheet tab strip.
    pub fn place(vp: &Viewport, extent: Size, top_right_busy: bool, bottom: i32) -> Self {
        let ui = vp.zoomed(1.0);
        let hit_w = ui.px(HIT_W);
        let pad = ui.px(PAD);
        let min_thumb = ui.px(MIN_THUMB);
        let min_win = ui.px(MIN_WINDOW);
        let bottom = bottom.clamp(0, vp.height);

        let want_v = extent.height > vp.height && vp.width >= min_win && bottom >= min_win;
        let want_h = extent.width > vp.width && vp.width >= min_win && bottom >= min_win;

        let v_top = if top_right_busy { ui.px(TOP_OVERLAY_CLEAR) } else { pad };
        let v_end = if want_h { bottom - hit_w } else { bottom - pad };
        let v_len = v_end - v_top;
        let v = if want_v {
            match thumb_span(vp.height, extent.height, vp.scroll_y, v_top, v_len, min_thumb) {
                Some((thumb_start, thumb_len, max_scroll)) => Bar {
                    hit: Rect::new(vp.width - hit_w, v_top, hit_w, v_len),
                    track_start: v_top,
                    track_len: v_len,
                    thumb_start,
                    thumb_len,
                    max_scroll,
                },
                None => Bar::default(),
            }
        } else {
            Bar::default()
        };

        let h_left = pad;
        let h_end = if v.present() { vp.width - hit_w } else { vp.width - pad };
        let h_len = h_end - h_left;
        let h = if want_h {
            match thumb_span(vp.width, extent.width, vp.scroll_x, h_left, h_len, min_thumb) {
                Some((thumb_start, thumb_len, max_scroll)) => Bar {
                    hit: Rect::new(h_left, bottom - hit_w, h_len, hit_w),
                    track_start: h_left,
                    track_len: h_len,
                    thumb_start,
                    thumb_len,
                    max_scroll,
                },
                None => Bar::default(),
            }
        } else {
            Bar::default()
        };

        Scrollbars { v, h, hit_w }
    }

    pub fn has_vertical(&self) -> bool {
        self.v.present()
    }

    pub fn has_horizontal(&self) -> bool {
        self.h.present()
    }

    /// Height reserved above `bottom` when the horizontal scrollbar is visible (for `ShowAllBar`).
    pub fn horizontal_height(&self) -> i32 {
        if self.h.present() { self.hit_w } else { 0 }
    }

    /// Vertical thumb rectangle, for tests and hit diagnostics.
    pub fn vertical_thumb(&self) -> Option<Rect> {
        self.v.present().then(|| Rect::new(self.v.hit.x, self.v.thumb_start, self.v.hit.w, self.v.thumb_len))
    }

    /// Horizontal thumb rectangle, for tests and hit diagnostics.
    pub fn horizontal_thumb(&self) -> Option<Rect> {
        self.h.present().then(|| Rect::new(self.h.thumb_start, self.h.hit.y, self.h.thumb_len, self.h.hit.h))
    }

    /// Which scrollbar and part (thumb vs track) content point (`x`, `y`) is over.
    pub fn hit(&self, x: i32, y: i32) -> Option<Hit> {
        if self.v.contains(x, y) {
            let on_thumb = y >= self.v.thumb_start && y < self.v.thumb_start + self.v.thumb_len;
            return Some(Hit { axis: Axis::Vertical, part: if on_thumb { Part::Thumb } else { Part::Track } });
        }
        if self.h.contains(x, y) {
            let on_thumb = x >= self.h.thumb_start && x < self.h.thumb_start + self.h.thumb_len;
            return Some(Hit { axis: Axis::Horizontal, part: if on_thumb { Part::Thumb } else { Part::Track } });
        }
        None
    }

    /// Starts dragging a scrollbar on press at (`x`, `y`). Clicking the track jumps the thumb
    /// center to the cursor immediately (`Some(new_scroll)`) and starts a live drag from there.
    pub fn press(&self, x: i32, y: i32, scroll_x: i32, scroll_y: i32) -> Option<(Option<i32>, Drag)> {
        let hit = self.hit(x, y)?;
        let (bar, pos, current) = match hit.axis {
            Axis::Vertical => (self.v, y, scroll_y),
            Axis::Horizontal => (self.h, x, scroll_x),
        };
        let travel = bar.travel();
        match hit.part {
            Part::Thumb => Some((
                None,
                Drag { axis: hit.axis, grab: pos, start_scroll: current.clamp(0, bar.max_scroll), travel, max_scroll: bar.max_scroll },
            )),
            Part::Track => {
                let off = (pos - bar.track_start - bar.thumb_len / 2).clamp(0, travel);
                let jumped = scroll_for(off, travel, bar.max_scroll);
                Some((
                    Some(jumped),
                    Drag { axis: hit.axis, grab: pos, start_scroll: jumped, travel, max_scroll: bar.max_scroll },
                ))
            }
        }
    }

    /// Draws present scrollbars onto `f`.
    pub fn draw(&self, f: &mut Frame, vp: &Viewport, hover: Option<Axis>, dragging: Option<Axis>) {
        if !self.v.present() && !self.h.present() {
            return;
        }
        let ui = vp.zoomed(1.0);
        let dark = theme::is_dark();
        let track_w = ui.px(TRACK_W);
        let thin = ui.px(THIN);
        let thick = ui.px(THICK);
        let inset = ui.px(INSET);
        let bg = f.background;
        let tint_target = if dark { Color::WHITE } else { Color::BLACK };

        let colors = |axis: Axis| -> (bool, Color, Color) {
            let active = dragging == Some(axis);
            let lit = active || hover == Some(axis);
            let track = mix(bg, tint_target, if active { 0.09 } else { 0.06 });
            let thumb = match (dark, active, lit) {
                (true, true, _) => Color::hex(0xB8B8B8),
                (true, false, true) => Color::hex(0x9C9C9C),
                (true, false, false) => Color::hex(0x787878),
                (false, true, _) => Color::hex(0x505050),
                (false, false, true) => Color::hex(0x707070),
                (false, false, false) => Color::hex(0x9A9A9A),
            };
            (lit, track, thumb)
        };

        if self.v.present() {
            let (lit, track, thumb) = colors(Axis::Vertical);
            let r = self.v.hit;
            if lit {
                f.fill(Rect::new(r.right() - track_w, r.y, track_w, r.h), track);
            }
            let w = if lit { thick } else { thin };
            f.fill(Rect::new(r.right() - inset - w, self.v.thumb_start, w, self.v.thumb_len), thumb);
        }

        if self.h.present() {
            let (lit, track, thumb) = colors(Axis::Horizontal);
            let r = self.h.hit;
            if lit {
                f.fill(Rect::new(r.x, r.bottom() - track_w, r.w, track_w), track);
            }
            let h = if lit { thick } else { thin };
            f.fill(Rect::new(self.h.thumb_start, r.bottom() - inset - h, self.h.thumb_len, h), thumb);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hidden_when_content_fits_and_shown_only_on_overflowing_axes() {
        let vp = Viewport::new(600, 400);
        let none = Scrollbars::place(&vp, Size { width: 600, height: 400 }, false, 400);
        assert!(!none.has_vertical() && !none.has_horizontal());

        let v_only = Scrollbars::place(&vp, Size { width: 600, height: 2000 }, false, 400);
        assert!(v_only.has_vertical() && !v_only.has_horizontal());

        let h_only = Scrollbars::place(&vp, Size { width: 2000, height: 400 }, false, 400);
        assert!(!h_only.has_vertical() && h_only.has_horizontal());

        let both = Scrollbars::place(&vp, Size { width: 2000, height: 2000 }, false, 400);
        assert!(both.has_vertical() && both.has_horizontal());
        // Corner stays free: vertical ends before horizontal starts, horizontal ends before vertical starts.
        let vt = both.vertical_thumb().unwrap();
        let ht = both.horizontal_thumb().unwrap();
        assert!(vt.bottom() <= ht.y);
        assert!(ht.right() <= vt.x);
    }

    #[test]
    fn huge_documents_keep_minimum_thumb_size_without_overflow() {
        let vp = Viewport { scroll_y: 25_000_000, ..Viewport::new(800, 600) };
        let sb = Scrollbars::place(&vp, Size { width: 800, height: 50_000_000 }, false, 600);
        let thumb = sb.vertical_thumb().unwrap();
        assert_eq!(thumb.h, MIN_THUMB);
        // Roughly halfway down the track.
        assert!((thumb.y - 280).abs() <= 20, "thumb.y = {}", thumb.y);
    }

    #[test]
    fn dragging_thumb_and_clicking_track_move_without_drift() {
        let vp = Viewport::new(500, 400);
        let sb = Scrollbars::place(&vp, Size { width: 2500, height: 4400 }, false, 400);
        let vt = sb.vertical_thumb().unwrap();
        // Grab middle of vertical thumb.
        let (jumped, drag) = sb.press(vt.x + vt.w / 2, vt.y + vt.h / 2, 0, 0).unwrap();
        assert_eq!(jumped, None, "pressing thumb does not jump");
        let (axis, end) = drag.scroll_at(vt.x, 10_000);
        assert_eq!(axis, Axis::Vertical);
        assert_eq!(end, 4000, "clamps to max_scroll");
        let (_, back) = drag.scroll_at(vt.x, vt.y + vt.h / 2);
        assert_eq!(back, 0, "returning to grab point restores exact scroll");

        // Click near bottom of vertical track jumps close to max_scroll.
        let (jumped, _) = sb.press(vt.x + vt.w / 2, 370, 0, 0).unwrap();
        assert!(jumped.unwrap() > 3000, "jumped={jumped:?}");
    }
}
