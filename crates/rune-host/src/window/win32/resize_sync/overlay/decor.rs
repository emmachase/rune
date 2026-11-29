//! A window's decoration, taken from DWM's own picture of it and rebuilt at any size: the border,
//! the rounding of the corners, and a standard title bar with its icon, text and buttons.
//!
//! Inside its frame, what DWM shows of a window is, from the back: the shadow; the window's
//! content (the title bar, for these purposes, is content of the top rows) clipped to the
//! window's shape; and the border drawn over that along the edge. For a pixel where the border
//! covers `b` of it and content shows through with weight `q`:
//!
//! ```text
//! frame  = border_color * b + under * q        (premultiplied; alpha = border_alpha * b + q)
//! pixel  = frame + shadow * (1 - frame_alpha)
//! ```
//!
//! What that leaves unexplained at a pixel (DWM draws a faint line along the top of a window
//! with no title bar, which shows where the border thins out) is kept as it is and added back.
//!
//! `b` and `q` depend only on how far the pixel is from the nearest two edges, so one corner's
//! worth of them describes the whole frame: along an edge they are what they are at the end of
//! the corner, and in the middle they are 0 and 1. They are solved from the picture at the
//! bottom-left corner, where what's under (the app's own content) is known. The title bar's
//! backdrop and icon are then recovered by undoing the same formula; its text and buttons are
//! drawn (`caption`), laid out for the frame's width as DWM lays them out.

#![allow(unsafe_code)]

use std::cell::RefCell;
use std::rc::Rc;

use windows_sys::Win32::Foundation::{HWND, RECT};
use windows_sys::Win32::UI::HiDpi::{GetSystemMetricsForDpi, SystemParametersInfoForDpi};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    GWL_STYLE, GetWindowLongW, GetWindowRect, GetWindowTextW, NONCLIENTMETRICSW, SM_CXPADDEDBORDER,
    SM_CXSIZEFRAME, SM_CXSMICON, SM_CYSIZE, SPI_GETNONCLIENTMETRICS, WS_MAXIMIZEBOX, WS_MINIMIZEBOX,
    WS_SYSMENU,
};

use super::caption::{Button, Kind, Painter, Text};
use super::shadow::Tile;

/// A title bar's text and where it goes. DWM draws it with DirectWrite, in the caption font,
/// centered on the bar's height, in a box from past the icon to the first button, ending in an
/// ellipsis when it doesn't fit. It doesn't start the text at the box's edge: the layout's
/// origin is two pixels in, less the first letter's side bearing rounded up to whole pixels, so
/// the ink starts at about the same place whatever the letter. Drawn the same way here it comes
/// out the same to the pixel.
#[doc(hidden)] pub struct Title {
    text: String,
    face: String,
    /// The font's size in pixels, and its weight.
    size: f32,
    weight: i32,
    /// The columns the icon is in, from the frame's left edge.
    icon: (i32, i32),
    /// Where the text's box starts, from the frame's left edge.
    x: i32,
    /// Where it ends and the buttons begin, from the frame's right edge.
    buttons: i32,
    /// The buttons, their rectangles measured from where they begin, and the window's dpi.
    glyphs: Vec<Button>,
    dpi: u32,
}

impl Title {
    /// The title of `hwnd`: its text, font and place in the title bar, by the system's own
    /// numbers. `bounds` is the window's visible frame and `rows` the title bar's height. `None`
    /// for a window whose title bar has no buttons to lay out.
    #[doc(hidden)] pub fn of(hwnd: HWND, dpi: u32, bounds: RECT, rows: i32) -> Option<Self> {
        // SAFETY: plain queries on a live window of this thread, each filling a buffer or struct
        // of the size it is given.
        unsafe {
            let mut ncm: NONCLIENTMETRICSW = std::mem::zeroed();
            ncm.cbSize = size_of::<NONCLIENTMETRICSW>() as u32;
            if SystemParametersInfoForDpi(SPI_GETNONCLIENTMETRICS, ncm.cbSize, (&raw mut ncm).cast(), 0, dpi) == 0 {
                return None;
            }
            let face = &ncm.lfCaptionFont.lfFaceName;
            let face = String::from_utf16_lossy(&face[..face.iter().position(|&c| c == 0).unwrap_or(face.len())]);
            let mut text = [0u16; 512];
            let n = GetWindowTextW(hwnd, text.as_mut_ptr(), text.len() as i32).max(0) as usize;
            let style = GetWindowLongW(hwnd, GWL_STYLE) as u32;
            if style & WS_SYSMENU == 0 {
                return None;
            }
            // The buttons, right to left, as DWM lays them out: each a multiple of 21/22 of the
            // caption button height, the last ending a pixel short of the frame's own right
            // margin, a row below the top, down to the client area. (What WM_GETTITLEBARINFOEX
            // reports is cut off at the window's edge when the window is narrower than its buttons.)
            let metric = |m| GetSystemMetricsForDpi(m, dpi);
            let border = ((dpi as i32 + 48) / 96).max(1);
            let base = (metric(SM_CYSIZE) as f32 * (21.0 / 22.0) + 0.5).floor();
            let wide = |twentyseconds: f32| (base * twentyseconds / 22.0 + 0.5).floor() as i32;
            let kinds: Vec<(Kind, i32)> = if style & (WS_MINIMIZEBOX | WS_MAXIMIZEBOX) != 0 {
                vec![(Kind::Close, wide(49.0)), (Kind::Maximize, wide(48.0)), (Kind::Minimize, wide(49.0))]
            } else {
                vec![(Kind::Close, wide(36.0))]
            };
            let buttons = border - 1 + kinds.iter().map(|k| k.1).sum::<i32>();
            let mut right = buttons - (border - 1);
            let glyphs = kinds
                .into_iter()
                .map(|(kind, width)| {
                    right -= width;
                    Button { kind, rect: [right, 1, right + width, rows] }
                })
                .collect();
            let mut wr: RECT = std::mem::zeroed();
            GetWindowRect(hwnd, &mut wr);
            // The icon sits two sizing borders in from the window's edge; the text's box starts a
            // padded border and the frame's border past the icon, and ends at the first button.
            let icon = 2 * (metric(SM_CXSIZEFRAME) + metric(SM_CXPADDEDBORDER)) - (bounds.left - wr.left);
            Some(Self {
                text: String::from_utf16_lossy(&text[..n]),
                face,
                size: -ncm.lfCaptionFont.lfHeight as f32,
                weight: ncm.lfCaptionFont.lfWeight,
                icon: (icon, icon + metric(SM_CXSMICON)),
                x: icon + metric(SM_CXSMICON) + metric(SM_CXPADDEDBORDER) + border,
                buttons,
                glyphs,
                dpi,
            })
        }
    }

    /// Draws what a first use otherwise pays for: the font, and the theme's picture of the buttons.
    #[doc(hidden)] pub fn warm(&self, painter: &Painter) {
        let text = Text { face: self.face.clone(), size: self.size, weight: self.weight, width: 64.0, height: 32.0 };
        painter.text(&self.text, &text, 0.0, 64, 32, [0; 3], [255; 3]).ok();
        painter.buttons(&[], self.dpi, true, 1, &[[0; 3]]).ok();
    }
}

/// The key of a title strip whose text fits its box.
const FITS: i32 = i32::MAX;

/// A pixel's border weight, content weight, and what of the picture those two don't explain
/// (premultiplied BGRA).
type Weights = (f32, f32, [f32; 4]);

/// Whether a pixel with these weights is the content's own pixel and nothing else.
fn plain((b, q, rest): Weights) -> bool {
    const NEAR: f32 = 0.002;
    b.abs() < NEAR && (q - 1.0).abs() < NEAR && rest.iter().all(|r| r.abs() < NEAR)
}

#[doc(hidden)] pub struct Decor {
    /// The client area's distance from the frame's edges: left, top, right, bottom.
    #[doc(hidden)] pub insets: [i32; 4],
    /// The side of the corner box the weights cover.
    corner: i32,
    /// Border and content weights for the top-left corner box, row by row.
    masks: Vec<Weights>,
    /// The same, solved at the top-left corner itself, for a window with no title bar: there
    /// the content runs under the top border, where at the bottom it stops short of it.
    top: Option<Vec<Weights>>,
    /// The border's color, premultiplied, and its alpha.
    border: [f32; 4],
    /// The title bar with border and rounding undone: BGR rows, `width` wide.
    caption: Vec<[u8; 3]>,
    width: i32,
    /// The title, which is drawn rather than copied, and what draws it.
    title: Option<(Title, Rc<Painter>)>,
    /// The bar's backdrop, row by row, and the color of the text on it.
    backdrop: Vec<[u8; 3]>,
    ink: [u8; 3],
    /// The text as last drawn: the width of the box it was laid out in (`FITS` for any box it
    /// fits in), and the strip: its width, and BGRA rows that wide.
    strip: RefCell<(i32, i32, Vec<u8>)>,
    /// The buttons drawn from the theme, BGR rows as wide as their side of the bar.
    buttons: Vec<[u8; 3]>,
}

impl Decor {
    /// The side of the corner box of a `w` x `h` frame whose corners have `radius`.
    fn corner_of(w: i32, h: i32, insets: [i32; 4], radius: i32) -> i32 {
        (radius + insets[0] + 4).min(w / 2).min(h / 2)
    }

    /// The parts of the client area (rectangles in it) whose pixels `new` asks `content` for.
    #[doc(hidden)] pub fn solve_needs(w: i32, h: i32, insets: [i32; 4], radius: i32) -> Vec<[i32; 4]> {
        let corner = Self::corner_of(w, h, insets, radius);
        let (cw, ch) = (w - insets[0] - insets[2], h - insets[1] - insets[3]);
        let mut needs = vec![[0, (h - corner - insets[1]).max(0), (corner - insets[0]).min(cw), ch]];
        if insets[1] <= insets[0] {
            needs.push([0, 0, (corner - insets[0]).min(cw), (corner - insets[1]).min(ch)]);
        }
        needs
    }

    /// `px` is DWM's picture of the frame (`w` x `h`, premultiplied BGRA), `tile` the shadow
    /// around it, `radius` its corners' radius in pixels, and `content` the app's own pixel
    /// (BGR) at a point of its client area. An error when the picture doesn't show that content,
    /// so the border can't be told from it.
    #[allow(clippy::too_many_arguments)]
    #[doc(hidden)] pub fn new(
        px: &[u8],
        w: i32,
        h: i32,
        insets: [i32; 4],
        tile: &Tile,
        radius: i32,
        title: Option<(Title, Rc<Painter>)>,
        content: &dyn Fn(i32, i32) -> [u8; 3],
    ) -> Result<Self, String> {
        if w < 4 || h < 4 || px.len() < (w * h * 4) as usize {
            return Err("the picture of the window is too small".into());
        }
        // The picture with the shadow taken out from behind it.
        let frame = |x: i32, y: i32| -> [f32; 4] {
            let i = ((y * w + x) * 4) as usize;
            let s = tile.sample(x, y, w, h).min(0.99);
            let a = ((f32::from(px[i + 3]) / 255.0 - s) / (1.0 - s)).clamp(0.0, 1.0);
            [f32::from(px[i]) / 255.0, f32::from(px[i + 1]) / 255.0, f32::from(px[i + 2]) / 255.0, a]
        };
        let border = if insets[0] > 0 { frame(0, h / 2) } else { [0.0; 4] };
        let corner = Self::corner_of(w, h, insets, radius);
        let under_at = |x: i32, y: i32| -> [f32; 3] {
            let (cx, cy) = (x - insets[0], y - insets[1]);
            if cx < 0 || cy < 0 || cx >= w - insets[0] - insets[2] || cy >= h - insets[1] - insets[3] {
                return [0.0; 3];
            }
            content(cx, cy).map(|v| f32::from(v) / 255.0)
        };
        // The bottom-left corner, flipped to stand for the top-left one.
        let mut masks = Vec::with_capacity((corner * corner) as usize);
        for cy in 0..corner {
            for cx in 0..corner {
                let (x, y) = (cx, h - 1 - cy);
                masks.push(solve(frame(x, y), border, under_at(x, y)));
            }
        }
        // Nothing but border, content and shadow is down there: what's left over says the
        // picture and the content aren't of the same frame.
        if masks.iter().any(|(_, _, rest)| rest.iter().any(|r| r.abs() > 0.03)) {
            return Err("the picture of the window doesn't match its content".into());
        }
        let rows = insets[1];
        let top = (rows <= insets[0]).then(|| {
            (0..corner * corner)
                .map(|i| solve(frame(i % corner, i / corner), border, under_at(i % corner, i / corner)))
                .collect()
        });
        let mut d = Self {
            insets,
            corner,
            masks,
            top,
            border,
            caption: Vec::new(),
            width: w,
            title: None,
            backdrop: Vec::new(),
            ink: [0; 3],
            strip: RefCell::new((-1, 0, Vec::new())),
            buttons: Vec::new(),
        };
        if rows > insets[0] {
            // Undo border and rounding where enough of the title bar shows to tell its color.
            let mut cap: Vec<Option<[u8; 3]>> = Vec::with_capacity((rows * w) as usize);
            for y in 0..rows {
                for x in 0..w {
                    let (b, q, _) = d.weights(x, y, w, h);
                    let f = frame(x, y);
                    cap.push((q > 0.5).then(|| [0, 1, 2].map(|c| (((f[c] - border[c] * b) / q).clamp(0.0, 1.0) * 255.0 + 0.5) as u8)));
                }
            }
            // Where it doesn't (under an opaque border, in the corners' cut), it is taken to be
            // the same as the nearest pixel that does: further in along the row, else the row below.
            let at = |cap: &[Option<[u8; 3]>], x: i32, y: i32| cap[(y * w + x) as usize];
            for y in (0..rows).rev() {
                for x in 0..w {
                    if at(&cap, x, y).is_none() {
                        let inward = if x < w / 2 {
                            (x..w / 2).find_map(|i| at(&cap, i, y))
                        } else {
                            (w / 2..=x).rev().find_map(|i| at(&cap, i, y))
                        };
                        let below = (y + 1 < rows).then(|| at(&cap, x, y + 1)).flatten();
                        cap[(y * w + x) as usize] = Some(inward.or(below).unwrap_or([0; 3]));
                    }
                }
            }
            d.caption = cap.into_iter().map(Option::unwrap_or_default).collect();
            if let Some((t, painter)) = title {
                // The backdrop is each row's commonest color: there is more of it than of icon,
                // text and glyphs, however narrow the window. The text is dark on a light bar
                // and light on a dark one.
                d.backdrop = (0..rows)
                    .map(|y| {
                        let mut row: Vec<[u8; 3]> = d.caption[(y * w) as usize..((y + 1) * w) as usize].to_vec();
                        row.sort_unstable();
                        let (mut best, mut run, mut longest) = (row[0], 1, 0);
                        for i in 1..=row.len() {
                            if i < row.len() && row[i] == row[i - 1] {
                                run += 1;
                            } else {
                                if run > longest {
                                    (longest, best) = (run, row[i - 1]);
                                }
                                run = 1;
                            }
                        }
                        best
                    })
                    .collect();
                let mid = d.backdrop[(rows / 2) as usize];
                let light = u32::from(mid[0]) + u32::from(mid[1]) + u32::from(mid[2]) > 384;
                d.ink = if light { [0; 3] } else { [255; 3] };
                d.buttons = painter.buttons(&t.glyphs, t.dpi, light, t.buttons, &d.backdrop).unwrap_or_default();
                d.title = Some((t, painter));
            }
        }
        Ok(d)
    }

    /// The border and content weights at `(x, y)` of a `w` x `h` frame.
    fn weights(&self, x: i32, y: i32, w: i32, h: i32) -> Weights {
        let (cx, cy) = (x.min(w - 1 - x), y.min(h - 1 - y));
        if cx >= self.corner && cy >= self.corner {
            return (0.0, 1.0, [0.0; 4]);
        }
        let masks = match &self.top {
            Some(top) if y < h - 1 - y => top,
            _ => &self.masks,
        };
        masks[(cy.min(self.corner - 1) * self.corner + cx.min(self.corner - 1)) as usize]
    }

    /// Draws the title for a frame `w` wide, if it isn't the one drawn last.
    #[doc(hidden)] pub fn prepare(&self, w: i32) {
        let Some((t, painter)) = &self.title else { return };
        let (rows, room) = (self.insets[1], (w - t.buttons - t.x).max(0));
        let text = Text { face: t.face.clone(), size: t.size, weight: t.weight, width: room as f32, height: rows as f32 };
        let origin = painter.overhang(&t.text, &text).map_or(0.0, |left| 2.0 + left.floor());
        // Text that fits is the same in any box it fits in: one strip does for all of those.
        // Otherwise the strip is the whole box.
        let (key, width) = match painter.width(&t.text, &text) {
            Ok(natural) if natural <= room as f32 => (FITS, (natural.ceil() as i32 + origin.max(0.0) as i32 + 2).min(room)),
            _ => (room, room),
        };
        if self.strip.borrow().0 == key {
            return;
        }
        let strip = if width > 0 {
            let mid = self.backdrop[(rows / 2) as usize];
            painter.text(&t.text, &text, origin, width, rows, self.ink, mid).unwrap_or_default()
        } else {
            Vec::new()
        };
        *self.strip.borrow_mut() = (key, width, strip);
    }

    /// The title bar's pixel at `(x, y)` when the frame is `w` wide. From the back: the
    /// backdrop; the buttons at the right, drawn from the theme; the title, drawn for this
    /// width, in the room between icon and buttons; and the icon on top, as DWM drew it.
    fn caption_at(&self, strip: &(i32, i32, Vec<u8>), x: i32, y: i32, w: i32) -> [u8; 3] {
        let at = |from: i32| self.caption[(y * self.width + from.clamp(0, self.width - 1)) as usize];
        let Some((t, _)) = &self.title else {
            return if x < w / 2 { at(x) } else { at(self.width - (w - x)) };
        };
        let back = self.backdrop[y as usize];
        let under = if w - x <= t.buttons {
            let column = t.buttons - (w - x);
            match self.buttons.get((y * t.buttons + column) as usize) {
                Some(p) => *p,
                // No theme to draw them from: the picture's, where it has them.
                None if self.width - (w - x) >= t.icon.1 => at(self.width - (w - x)),
                None => back,
            }
        } else {
            let i = x - t.x;
            let o = ((y * strip.1 + i) * 4) as usize;
            match strip.2.get(o..o + 3) {
                Some(p) if i >= 0 && i < strip.1 => {
                    let p = [p[0], p[1], p[2]];
                    // Where the strip has no text it has the middle row's backdrop; each row has its own.
                    if p == self.backdrop[(self.insets[1] / 2) as usize] { back } else { p }
                }
                _ => back,
            }
        };
        if (t.icon.0..t.icon.1).contains(&x) {
            // The icon's pixels are the picture's that aren't backdrop; the rest of its box
            // is clear, and in a window too narrow for both shows the buttons under it.
            let p = at(x);
            if (0..3).any(|c| (i32::from(p[c]) - i32::from(back[c])).abs() > 3) {
                return p;
            }
        }
        under
    }

    /// Fills a block of a `w` x `h` frame, whose top-left pixel is `(x0, y0)`, with rows of
    /// `width` premultiplied BGRA pixels. `content` is the app's pixel at a point of the client
    /// area. Without `shadow`, the real window is still showing underneath with its own: pixels
    /// that aren't opaque are left to it.
    #[allow(clippy::too_many_arguments)]
    #[doc(hidden)] pub fn fill(&self, out: &mut [u8], width: usize, x0: i32, y0: i32, w: i32, h: i32, tile: &Tile, shadow: bool, content: &dyn Fn(i32, i32) -> [u8; 3]) {
        let strip = self.strip.borrow();
        let (k, titled) = (self.corner, !self.caption.is_empty());
        for (j, row) in out.chunks_exact_mut(width * 4).enumerate() {
            let y = y0 + j as i32;
            // Between the corners a row of the title bar is all the bar's own pixels, unless the
            // border runs along it.
            let bar = titled && y < self.insets[1] && plain(self.weights(k.min(w / 2), y, w, h));
            for (i, p) in row.as_chunks_mut::<4>().0.iter_mut().enumerate() {
                let x = x0 + i as i32;
                *p = if bar && x >= k && x < w - k {
                    let c = self.caption_at(&strip, x, y, w);
                    [c[0], c[1], c[2], 255]
                } else {
                    self.pixel(&strip, x, y, w, h, tile, shadow, content)
                };
            }
        }
    }

    /// The pixel at `(x, y)` of a `w` x `h` frame (see `fill`).
    #[allow(clippy::too_many_arguments)]
    fn pixel(&self, strip: &(i32, i32, Vec<u8>), x: i32, y: i32, w: i32, h: i32, tile: &Tile, shadow: bool, content: &dyn Fn(i32, i32) -> [u8; 3]) -> [u8; 4] {
        let (b, q, rest) = self.weights(x, y, w, h);
        let under = if y < self.insets[1] && !self.caption.is_empty() {
            self.caption_at(strip, x, y, w)
        } else {
            let (cx, cy) = (x - self.insets[0], y - self.insets[1]);
            if cx < 0 || cy < 0 || cx >= w - self.insets[0] - self.insets[2] || cy >= h - self.insets[1] - self.insets[3] {
                [0; 3]
            } else {
                content(cx, cy)
            }
        };
        let mut a = (self.border[3] * b + q + rest[3]).clamp(0.0, 1.0);
        if !shadow && a < 0.999 {
            return [0; 4];
        }
        let color = [0, 1, 2].map(|c| (self.border[c] * b + f32::from(under[c]) / 255.0 * q + rest[c]).clamp(0.0, 1.0));
        if shadow {
            a += tile.sample(x, y, w, h) * (1.0 - a);
        }
        [
            (color[0] * 255.0 + 0.5) as u8,
            (color[1] * 255.0 + 0.5) as u8,
            (color[2] * 255.0 + 0.5) as u8,
            (a.min(1.0) * 255.0 + 0.5) as u8,
        ]
    }

    /// How many rows in from an edge its pixels are more than plain content, going by `masks`
    /// at the end of the corner box; `across` for columns in from a side.
    fn depth(&self, masks: &[Weights], across: bool) -> i32 {
        let at = |i: i32| masks[if across { (self.corner - 1) * self.corner + i } else { i * self.corner + self.corner - 1 } as usize];
        (0..self.corner).rev().find(|&i| !plain(at(i))).map_or(0, |i| i + 1)
    }

    /// The parts of a `w` x `h` frame that aren't plain content, as rectangles in it: the title
    /// bar, the corners, and the edges between them.
    #[doc(hidden)] pub fn parts(&self, w: i32, h: i32) -> Vec<[i32; 4]> {
        let k = self.corner;
        let (top, bottom) = (self.insets[1].max(k).min(h), self.insets[3].max(k).min(h));
        let mut parts = Vec::with_capacity(8);
        if self.caption.is_empty() {
            let edge = self.insets[1].max(self.depth(self.top.as_deref().unwrap_or(&self.masks), false));
            parts.extend([[0, 0, k, top], [w - k, 0, w, top], [k, 0, w - k, edge.min(top)]]);
        } else {
            parts.push([0, 0, w, top]);
        }
        let edge = self.insets[3].max(self.depth(&self.masks, false));
        parts.extend([[0, h - bottom, k, h], [w - k, h - bottom, w, h], [k, h - edge.min(bottom), w - k, h]]);
        let (left, right) = (self.insets[0].max(self.depth(&self.masks, true)), self.insets[2].max(self.depth(&self.masks, true)));
        parts.extend([[0, top, left, h - bottom], [w - right, top, w, h - bottom]]);
        parts
    }

    /// The rectangles of the client area whose pixels `pixel` asks `content` for when the frame
    /// is `w` x `h`: where `parts` reach into it.
    #[doc(hidden)] pub fn needs(&self, w: i32, h: i32) -> Vec<[i32; 4]> {
        let [l, t, r, b] = self.insets;
        self.parts(w, h)
            .into_iter()
            .filter_map(|p| {
                let (x0, y0, x1, y1) = (p[0].max(l), p[1].max(t), p[2].min(w - r), p[3].min(h - b));
                (x1 > x0 && y1 > y0).then_some([x0 - l, y0 - t, x1 - l, y1 - t])
            })
            .collect()
    }
}

/// The border and content weights that best explain a frame pixel `f` (premultiplied, with
/// alpha), given the border's color and what's under.
fn solve(f: [f32; 4], border: [f32; 4], under: [f32; 3]) -> Weights {
    // Four equations, one per channel and one for alpha, in the two weights: least squares.
    let rows = [(border[0], under[0], f[0]), (border[1], under[1], f[1]), (border[2], under[2], f[2]), (border[3], 1.0, f[3])];
    let (mut aa, mut ab, mut bb, mut af, mut bf) = (0.0, 0.0, 0.0, 0.0, 0.0);
    for (a, b, v) in rows {
        aa += a * a;
        ab += a * b;
        bb += b * b;
        af += a * v;
        bf += b * v;
    }
    let det = aa * bb - ab * ab;
    let (b, q) = if det.abs() > 1e-5 {
        ((af * bb - bf * ab) / det, (bf * aa - af * ab) / det)
    } else if border[3] > 0.0 {
        // Border and content can't be told apart by color: go by alpha, border first.
        let b = (f[3] / border[3]).min(1.0);
        (b, f[3] - border[3] * b)
    } else {
        (0.0, f[3])
    };
    let (b, q) = (b.clamp(0.0, 1.0), q.clamp(0.0, 1.0));
    let rest = [0, 1, 2, 3].map(|c| f[c] - border[c] * b - if c < 3 { under[c] } else { 1.0 } * q);
    (b, q, rest)
}
