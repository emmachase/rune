use super::overlay::decor::Decor;
use super::overlay::shadow::Tile;

/// The client area's distance from the frame's edges: a border at the sides and bottom, and a
/// title bar.
const INSETS: [i32; 4] = [1, 31, 1, 1];
const RADIUS: i32 = 8;
/// The border's color, premultiplied, and its alpha.
const BORDER: [f32; 4] = [0.1, 0.12, 0.14, 0.5];
const BAR: [u8; 3] = [32, 34, 36];

/// How much of the pixel `(x, y)` a `w` x `h` rectangle covers once it is inset by `inset` and
/// its corners are rounded by `radius`.
fn coverage(x: i32, y: i32, w: i32, h: i32, inset: f32, radius: f32) -> f32 {
    const N: i32 = 8;
    let (right, bottom) = (w as f32 - inset, h as f32 - inset);
    let mut n = 0;
    for j in 0..N {
        for i in 0..N {
            let (px, py) = (x as f32 + (i as f32 + 0.5) / N as f32, y as f32 + (j as f32 + 0.5) / N as f32);
            if px < inset || px >= right || py < inset || py >= bottom {
                continue;
            }
            let (cx, cy) = (px.clamp(inset + radius, right - radius), py.clamp(inset + radius, bottom - radius));
            n += i32::from((px - cx).powi(2) + (py - cy).powi(2) <= radius * radius);
        }
    }
    n as f32 / (N * N) as f32
}

fn content(x: i32, y: i32) -> [u8; 3] {
    [(30 + (x * 7 + y * 3) % 200) as u8, (40 + (x * 5 + y * 11) % 190) as u8, (50 + (x * 13 + y * 2) % 180) as u8]
}

/// A window's picture the way DWM composes one: the title bar and the content clipped to the
/// rounded frame, the border along its edge, the shadow behind. Premultiplied BGRA.
fn picture(w: i32, h: i32, tile: &Tile) -> Vec<u8> {
    let mut px = Vec::with_capacity((w * h * 4) as usize);
    for y in 0..h {
        for x in 0..w {
            let (outer, inner) = (coverage(x, y, w, h, 0.0, RADIUS as f32), coverage(x, y, w, h, 1.0, RADIUS as f32 - 1.0));
            let (b, q) = (outer - inner, inner);
            let (cx, cy) = (x - INSETS[0], y - INSETS[1]);
            let under = if y < INSETS[1] {
                BAR
            } else if cx < 0 || cy < 0 || cx >= w - INSETS[0] - INSETS[2] || cy >= h - INSETS[1] - INSETS[3] {
                [0; 3]
            } else {
                content(cx, cy)
            };
            let alpha = BORDER[3] * b + q;
            for c in 0..3 {
                px.push(((BORDER[c] * b + f32::from(under[c]) / 255.0 * q) * 255.0 + 0.5) as u8);
            }
            px.push(((alpha + tile.sample(x, y, w, h) * (1.0 - alpha)) * 255.0 + 0.5) as u8);
        }
    }
    px
}

/// The largest difference, in any channel, between `decor`'s parts of a `w` x `h` frame and the
/// same pixels of `expected`.
fn worst(decor: &Decor, tile: &Tile, expected: &[u8], w: i32, h: i32) -> i32 {
    let mut worst = 0;
    for [left, top, right, bottom] in decor.parts(w, h) {
        if right <= left || bottom <= top {
            continue;
        }
        let width = (right - left) as usize;
        let mut out = vec![0u8; width * (bottom - top) as usize * 4];
        decor.fill(&mut out, width, left, top, w, h, tile, true, &content);
        for (i, got) in out.chunks_exact(4).enumerate() {
            let (x, y) = (left + (i % width) as i32, top + (i / width) as i32);
            let want = &expected[((y * w + x) * 4) as usize..][..4];
            worst = worst.max((0..4).map(|c| (i32::from(got[c]) - i32::from(want[c])).abs()).max().unwrap_or(0));
        }
    }
    worst
}

#[test]
fn shadow_tile_reaches_as_far_as_dwm_s_and_is_stronger_for_a_dark_frame() {
    let light = Tile::new(96, true, false);
    assert_eq!(light.margins, [64, 32, 64, 96]);
    assert_eq!(Tile::new(192, true, false).margins, [128, 64, 128, 192]);
    let dark = Tile::new(96, true, true);
    // Just below the middle of the bottom edge, where the shadow is at its densest.
    let (l, d) = (light.sample(200, 302, 400, 300), dark.sample(200, 302, 400, 300));
    assert!(l > 0.2 && l < 0.6, "light shadow under the window: {l}");
    assert!(d > l * 1.5, "a dark frame's shadow is about twice as strong: {d} against {l}");
    // Past its reach there is none.
    assert_eq!(light.sample(-80, 150, 400, 300), 0.0);
    assert_eq!(light.sample(200, 420, 400, 300), 0.0);
}

#[test]
fn decoration_taken_from_one_size_draws_the_frame_at_others() {
    let tile = Tile::new(96, true, false);
    let (w, h) = (300, 200);
    let px = picture(w, h, &tile);
    let decor = Decor::new(&px, w, h, INSETS, &tile, RADIUS, None, &content).expect("a decoration from a matching picture");
    assert_eq!(decor.insets, INSETS);
    // At the size it was taken from it gives the picture back.
    assert!(worst(&decor, &tile, &px, w, h) <= 2);
    // Wider and taller, narrower and shorter: the corners, the border and the title bar are
    // where a frame of that size has them, over that size's content.
    for (w, h) in [(437, 311), (220, 150), (300, 420)] {
        let off = worst(&decor, &tile, &picture(w, h, &tile), w, h);
        assert!(off <= 3, "{w}x{h}: off by {off} of 255");
    }
}

#[test]
fn decoration_asks_only_for_the_content_under_its_corners_and_edges() {
    let tile = Tile::new(96, true, false);
    let (w, h) = (300, 200);
    let decor = Decor::new(&picture(w, h, &tile), w, h, INSETS, &tile, RADIUS, None, &content).expect("a decoration");
    let (cw, ch) = (w - INSETS[0] - INSETS[2], h - INSETS[1] - INSETS[3]);
    let needs = decor.needs(w, h);
    assert!(!needs.is_empty());
    for [left, top, right, bottom] in needs {
        assert!(left >= 0 && top >= 0 && right <= cw && bottom <= ch, "inside the client area");
        // With a title bar over the top corners, only the bottom corners blend with content.
        assert!(top >= ch - 16 && (right <= 16 || left >= cw - 16), "a bottom corner: {left},{top}-{right},{bottom}");
    }
}

#[test]
fn decoration_refuses_a_picture_that_shows_other_content() {
    let tile = Tile::new(96, true, false);
    let (w, h) = (300, 200);
    let px = picture(w, h, &tile);
    let other = |x: i32, y: i32| content(x + 9, y + 5).map(|v| 255 - v);
    assert!(Decor::new(&px, w, h, INSETS, &tile, RADIUS, None, &other).is_err());
}
