//! The shadow DWM draws around a window, made the way DWM makes it, so a window whose picture
//! is drawn somewhere else for a while (`overlay`) has the same one there.
//!
//! DWM doesn't blur each window's rectangle. It draws one small black square into a tile, runs
//! two Gaussian blurs of the square's alpha over it, and stretches the tile around every window
//! as a nine-grid: corners as they are, edges stretched along their length. An active window's
//! shadow has four numbers, the first two scaled by dpi / 96; a window in dark mode has a
//! stronger one than a light window:
//!
//! - `EXTENT`: the wide shadow reaches this far. Its blur's standard deviation is a third of it,
//!   and it sits half of it lower than the window.
//! - `NEAR`: three times the standard deviation of the tight shadow, which sits 2 px (scaled)
//!   lower than the window.
//! - the opacity of each.
//!
//! The tile is `2 * extent + inner` square, the square in its middle `inner` wide (`extent`,
//! unless the border is very thick). The window's place in the tile is the square moved up by
//! half the extent, which leaves margins of `extent` left and right, half of it above and one
//! and a half below.

/// How far an active window's wide shadow reaches, in pixels at 96 dpi.
const EXTENT: f32 = 64.0;
/// Three standard deviations of its tight shadow.
const NEAR: f32 = 128.0 / 3.0;
/// The opacity of the wide and of the tight shadow, for a light window and for a dark one.
const LIGHT: (f32, f32) = (0.28, 0.22);
const DARK: (f32, f32) = (0.56, 0.55);
/// A rounded window's corner radius, in pixels at 96 dpi.
#[doc(hidden)] pub const RADIUS: f32 = 8.0;

/// The tile, and where the window sits in it.
#[doc(hidden)] pub struct Tile {
    size: usize,
    /// Opacity of black, row by row.
    alpha: Vec<f32>,
    /// The shadow's reach past the window: left, top, right, bottom.
    #[doc(hidden)] pub margins: [i32; 4],
    /// The width and height of the square.
    inner: i32,
    /// How far into the window the corner pieces of the nine-grid reach: what lies between
    /// them is stretched. The corner radius and three pixels more at 96 dpi (four at 192).
    corner: i32,
}

/// A Gaussian blur along one axis of a square grid, as far as three deviations reach. The grid
/// is the same mirrored left to right and top to bottom, so a quarter of it is worked out and
/// the rest copied.
fn blur(src: &[f32], n: usize, sigma: f32, along_x: bool) -> Vec<f32> {
    if sigma <= 0.0 {
        return src.to_vec();
    }
    let reach = (sigma * 3.0).ceil() as i32 + 1;
    let kernel: Vec<f32> = (-reach..=reach).map(|i| (-(i * i) as f32 / (2.0 * sigma * sigma)).exp()).collect();
    let total: f32 = kernel.iter().sum();
    let mut out = vec![0.0; n * n];
    let half = n.div_ceil(2);
    for y in 0..half {
        for x in 0..half {
            let (at, step) = if along_x { (x as i32, 1) } else { (y as i32, n as i32) };
            let base = (y * n + x) as i32 - at * step;
            let (from, to) = ((at - reach).max(0), (at + reach).min(n as i32 - 1));
            let mut v = 0.0;
            for p in from..=to {
                v += kernel[(p - at + reach) as usize] * src[(base + p * step) as usize];
            }
            let v = v / total;
            for (yy, xx) in [(y, x), (y, n - 1 - x), (n - 1 - y, x), (n - 1 - y, n - 1 - x)] {
                out[yy * n + xx] = v;
            }
        }
    }
    out
}

impl Tile {
    /// An active window's shadow at `dpi`, for a window with rounded corners or square ones,
    /// in dark mode or not.
    #[doc(hidden)] pub fn new(dpi: u32, round: bool, dark: bool) -> Self {
        let scale = dpi as f32 / 96.0;
        let (wide_opacity, near_opacity) = if dark { DARK } else { LIGHT };
        let radius = if round { RADIUS } else { 0.0 };
        let (a, b) = (EXTENT * scale, NEAR * scale);
        // The border is a pixel thick at 96 dpi.
        let inner = ((scale + 2.0) * 2.0).max(a);
        let size = (2.0 * a + inner).round() as usize;
        // The square the shadows are cast by, its corners rounded as the window's are: how much
        // of each pixel it covers, from a grid of samples.
        let (lo, hi, r) = (a, a + inner, (radius * scale).min(inner / 2.0));
        let covers = |x: f32, y: f32| {
            if x < lo || x >= hi || y < lo || y >= hi {
                return false;
            }
            // Inside a corner's square, it's the circle that decides.
            let (cx, cy) = (x.clamp(lo + r, hi - r), y.clamp(lo + r, hi - r));
            (x - cx).powi(2) + (y - cy).powi(2) <= r * r
        };
        const SAMPLES: usize = 4;
        let mut shape = vec![0.0f32; size * size];
        for y in 0..size {
            for x in 0..size {
                let mut n = 0;
                for j in 0..SAMPLES {
                    for i in 0..SAMPLES {
                        n += u32::from(covers(
                            x as f32 + (i as f32 + 0.5) / SAMPLES as f32,
                            y as f32 + (j as f32 + 0.5) / SAMPLES as f32,
                        ));
                    }
                }
                shape[y * size + x] = n as f32 / (SAMPLES * SAMPLES) as f32;
            }
        }
        let cast = |sigma: f32| blur(&blur(&shape, size, sigma, true), size, sigma, false);
        let (wide, near) = (cast(a / 3.0), cast(b / 3.0));
        // The tight shadow is drawn this much higher than the wide one.
        let rise = a / 2.0 - 2.0 * scale;
        let mut alpha = vec![0.0; size * size];
        for y in 0..size {
            // A row of the tight shadow, `rise` further down in its own picture.
            let from = y as f32 + rise;
            let (r0, f) = (from.floor() as usize, from.fract());
            for x in 0..size {
                let row = |r: usize| if r < size { near[r * size + x] } else { 0.0 };
                let n = near_opacity * (row(r0) * (1.0 - f) + row(r0 + 1) * f);
                alpha[y * size + x] = n + wide_opacity * wide[y * size + x] * (1.0 - n);
            }
        }
        let (m, half) = ((a + 0.5) as i32, (a * 0.5 + 0.5) as i32);
        Self {
            size,
            alpha,
            margins: [m, half, m, (a * 1.5 + 0.5) as i32],
            inner: inner.round() as i32,
            corner: (dpi as i32 + 48) / 96 + 2 + (radius * scale).round() as i32,
        }
    }

    fn at(&self, x: usize, y: usize) -> f32 {
        self.alpha[y.min(self.size - 1) * self.size + x.min(self.size - 1)]
    }

    /// Where along the tile a point `p` pixels from the window's near edge falls, for a window
    /// `len` long with margin `m` before it: as it is in the corner pieces, stretched between.
    fn along(&self, p: i32, len: i32, m: i32) -> f32 {
        let k = self.corner.min(len / 2).min(self.inner / 2);
        if p < k {
            (p + m) as f32
        } else if p >= len - k {
            (m + self.inner + (p - len)) as f32
        } else {
            (m + k) as f32 + ((p - k) as f32 + 0.5) * (self.inner - 2 * k) as f32 / (len - 2 * k) as f32 - 0.5
        }
    }

    /// The shadow's opacity at `(x, y)`, measured from the top-left corner of a window whose
    /// frame is `w` x `h`.
    #[doc(hidden)] pub fn sample(&self, x: i32, y: i32, w: i32, h: i32) -> f32 {
        let (u, v) = (self.along(x, w, self.margins[0]), self.along(y, h, self.margins[1]));
        if u < 0.0 || v < 0.0 || u > (self.size - 1) as f32 || v > (self.size - 1) as f32 {
            return 0.0;
        }
        let (u0, v0) = (u.floor(), v.floor());
        let (fu, fv) = (u - u0, v - v0);
        let (x0, y0) = (u0 as usize, v0 as usize);
        let top = self.at(x0, y0) * (1.0 - fu) + self.at(x0 + 1, y0) * fu;
        let bottom = self.at(x0, y0 + 1) * (1.0 - fu) + self.at(x0 + 1, y0 + 1) * fu;
        top * (1.0 - fv) + bottom * fv
    }

    /// Writes the shadow as premultiplied pixels (black, so the same in BGRA and RGBA) into
    /// `out`, zeroed rows of `width` pixels, for the block whose top-left pixel is `(x0, y0)`
    /// from the corner of a `w` x `h` frame.
    #[doc(hidden)] pub fn fill(&self, out: &mut [u8], width: usize, x0: i32, y0: i32, w: i32, h: i32) {
        let last = (self.size - 1) as f32;
        let split = |u: f32| {
            let u = u.clamp(0.0, last);
            (u.floor() as usize, u.fract())
        };
        let cols: Vec<(usize, f32)> = (0..width).map(|i| split(self.along(x0 + i as i32, w, self.margins[0]))).collect();
        // The tile's columns this block reads, and one more: a row of the tile is blended once
        // for each row of the block, and every pixel then reads two entries of it.
        let (first, past) = (cols.iter().map(|c| c.0).min().unwrap_or(0), cols.iter().map(|c| c.0).max().unwrap_or(0) + 2);
        let mut line = vec![0.0f32; past - first];
        for (j, row) in out.chunks_exact_mut(width * 4).enumerate() {
            let (r0, fv) = split(self.along(y0 + j as i32, h, self.margins[1]));
            for (c, v) in line.iter_mut().enumerate() {
                *v = (self.at(first + c, r0) * (1.0 - fv) + self.at(first + c, r0 + 1) * fv) * 255.0;
            }
            for (px, &(c0, fu)) in row.as_chunks_mut::<4>().0.iter_mut().zip(&cols) {
                let a = line[c0 - first] * (1.0 - fu) + line[c0 - first + 1] * fu;
                px[3] = (a + 0.5) as u8;
            }
        }
    }
}
