//! Draws a standard title bar's text and caption buttons the way DWM does, for the picture of a
//! window the overlay shows (`overlay`): the text with DirectWrite through Direct2D, grayscale
//! antialiasing, one line, cut short with an ellipsis when it doesn't fit; the buttons' glyphs
//! from the theme's own picture of them.
//!
//! `d2d1.dll` and `dwrite.dll` load when the first painter is made, not at launch.

#![allow(unsafe_code)]

use std::cell::OnceCell;
use std::ffi::c_void;
use std::ptr::null_mut;

use windows::Win32::Foundation::{FreeLibrary, RECT};
use windows::Win32::Graphics::Direct2D::Common::{
    D2D_RECT_F, D2D1_ALPHA_MODE_IGNORE, D2D1_COLOR_F, D2D1_PIXEL_FORMAT,
};
use windows::Win32::Graphics::Direct2D::{
    D2D1_DRAW_TEXT_OPTIONS_NONE, D2D1_FACTORY_TYPE_SINGLE_THREADED, D2D1_RENDER_TARGET_PROPERTIES,
    D2D1_RENDER_TARGET_TYPE_DEFAULT, D2D1_TEXT_ANTIALIAS_MODE_GRAYSCALE, ID2D1Factory,
};
use windows::Win32::Graphics::DirectWrite::{
    DWRITE_FACTORY_TYPE_SHARED, DWRITE_FONT_STRETCH_NORMAL, DWRITE_FONT_STYLE_NORMAL,
    DWRITE_FONT_WEIGHT, DWRITE_MEASURING_MODE_NATURAL, DWRITE_PARAGRAPH_ALIGNMENT_CENTER,
    DWRITE_TEXT_METRICS, DWRITE_TRIMMING, DWRITE_TRIMMING_GRANULARITY_CHARACTER,
    DWRITE_WORD_WRAPPING_NO_WRAP, IDWriteFactory, IDWriteTextFormat,
};
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM;
use windows::Win32::Graphics::Gdi::{
    BITMAPINFO, BITMAPINFOHEADER, CreateCompatibleDC, CreateDIBSection, DIB_RGB_COLORS, DeleteDC,
    DeleteObject, GetDC, ReleaseDC, SelectObject,
};
use windows::Win32::System::LibraryLoader::{LOAD_LIBRARY_AS_DATAFILE, LoadLibraryExW};
use windows::Win32::UI::Controls::{
    CloseThemeData, GetCurrentThemeName, GetThemeMargins, GetThemeRect, GetThemeStream,
    OpenThemeData, THEME_PROPERTY_SYMBOL_ID,
};
use windows::core::{GUID, HRESULT, Interface, PCWSTR, w};

/// `TMT_DISKSTREAM`: the theme's one picture of every window part, a PNG in the theme file.
const TMT_DISKSTREAM: i32 = 213;
/// `TMT_ATLASRECT`: where a part is in that picture.
const TMT_ATLASRECT: i32 = 8002;
/// `TMT_CONTENTMARGINS`.
const TMT_CONTENTMARGINS: u32 = 3602;

#[doc(hidden)] pub struct Painter {
    d2d: ID2D1Factory,
    dw: IDWriteFactory,
    /// The theme's picture of window parts, once it has been asked for: RGBA rows and its width.
    atlas: OnceCell<Option<(Vec<u8>, i32)>>,
}

/// A caption button: which one, and its rectangle (left, top, right, bottom).
#[derive(Clone, Copy, Debug)]
#[doc(hidden)] pub struct Button {
    #[doc(hidden)] pub kind: Kind,
    #[doc(hidden)] pub rect: [i32; 4],
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[doc(hidden)] pub enum Kind {
    Close,
    Maximize,
    Minimize,
}

/// A line of text: its font, and the size of the box it is laid out in. Text wider than the box
/// ends in an ellipsis; it is centered on the box's height.
#[derive(Clone, Debug)]
#[doc(hidden)] pub struct Text {
    #[doc(hidden)] pub face: String,
    /// The font's size in pixels (its em).
    #[doc(hidden)] pub size: f32,
    #[doc(hidden)] pub weight: i32,
    #[doc(hidden)] pub width: f32,
    #[doc(hidden)] pub height: f32,
}

fn text_error(e: windows::core::Error) -> String {
    format!("title text: {e}")
}

impl Painter {
    #[doc(hidden)] pub fn new() -> Result<Self, String> {
        type D2d = unsafe extern "system" fn(i32, *const GUID, *const c_void, *mut *mut c_void) -> HRESULT;
        type Dwrite = unsafe extern "system" fn(i32, *const GUID, *mut *mut c_void) -> HRESULT;
        // SAFETY: system DLLs by name; the entry points have the signatures d2d1.h and dwrite.h
        // declare, and the pointer each writes is an owned reference to the interface asked for.
        unsafe {
            let entry = |dll: &str, name: &std::ffi::CStr| {
                let lib = crate::platform::win32::load_system_dll(dll);
                if lib.is_null() {
                    return Err(format!("{dll} did not load"));
                }
                windows_sys::Win32::System::LibraryLoader::GetProcAddress(lib, name.as_ptr().cast())
                    .ok_or_else(|| format!("{dll} has no {}", name.to_string_lossy()))
            };
            let create: D2d = std::mem::transmute(entry("d2d1.dll", c"D2D1CreateFactory")?);
            let mut raw = null_mut();
            create(D2D1_FACTORY_TYPE_SINGLE_THREADED.0, &ID2D1Factory::IID, std::ptr::null(), &mut raw)
                .ok()
                .map_err(|e| format!("D2D1CreateFactory: {e}"))?;
            let d2d = ID2D1Factory::from_raw(raw);
            let create: Dwrite = std::mem::transmute(entry("dwrite.dll", c"DWriteCreateFactory")?);
            let mut raw = null_mut();
            create(DWRITE_FACTORY_TYPE_SHARED.0, &IDWriteFactory::IID, &mut raw)
                .ok()
                .map_err(|e| format!("DWriteCreateFactory: {e}"))?;
            Ok(Self { d2d, dw: IDWriteFactory::from_raw(raw), atlas: OnceCell::new() })
        }
    }

    /// The theme's picture of window parts, decoded.
    fn atlas(&self, theme: windows::Win32::UI::Controls::HTHEME) -> Option<&(Vec<u8>, i32)> {
        self.atlas
            .get_or_init(|| {
                // SAFETY: the theme file is loaded as data to reach the picture in it; the stream
                // is `len` bytes inside that module, read before the module is let go.
                unsafe {
                    let mut name = [0u16; 520];
                    GetCurrentThemeName(&mut name, None, None).ok()?;
                    let file = LoadLibraryExW(PCWSTR(name.as_ptr()), None, LOAD_LIBRARY_AS_DATAFILE).ok()?;
                    let (mut data, mut len) = (null_mut::<c_void>(), 0u32);
                    let found = GetThemeStream(theme, 0, 0, TMT_DISKSTREAM, &mut data, Some(&mut len), Some(file.into()));
                    let decoded = found.ok().and_then(|()| {
                        let bytes = std::slice::from_raw_parts(data as *const u8, len as usize);
                        let png = rune_codecs::png::decode_rgba8(bytes, rune_codecs::DecodeLimits::default()).ok()?;
                        Some((png.pixels, png.info.width as i32))
                    });
                    FreeLibrary(file).ok();
                    decoded
                }
            })
            .as_ref()
    }

    /// The caption buttons at rest, as DWM draws them: each one's glyph, taken from the theme's
    /// picture (class "DWMWindow"), centered in its rectangle. `light` says the bar is light,
    /// which takes the dark glyphs. The glyphs are laid over `backdrop` (one color a row) on a
    /// strip `width` wide; the buttons' rectangles are in the strip's coordinates. BGR rows.
    #[doc(hidden)] pub fn buttons(&self, buttons: &[Button], dpi: u32, light: bool, width: i32, backdrop: &[[u8; 3]]) -> Result<Vec<[u8; 3]>, String> {
        let rows = backdrop.len() as i32;
        let mut out: Vec<[u8; 3]> = backdrop.iter().flat_map(|row| std::iter::repeat_n(*row, width as usize)).collect();
        // SAFETY: theme calls on a handle opened here and closed below.
        let theme = unsafe { OpenThemeData(None, w!("DWMWindow")) };
        if theme.is_invalid() {
            return Err("no DWMWindow theme data".into());
        }
        let Some((px, atlas_width)) = self.atlas(theme) else {
            // SAFETY: closes the handle opened above.
            unsafe { CloseThemeData(theme).ok() };
            return Err("the theme's picture of window parts could not be read".into());
        };
        // A set of glyphs for each of four scales, dark ones and light ones.
        let scale = match dpi {
            192.. => 3,
            144.. => 2,
            120.. => 1,
            _ => 0,
        };
        for b in buttons {
            let part = match (b.kind, light) {
                (Kind::Close, true) => 11,
                (Kind::Maximize, true) => 19,
                (Kind::Minimize, true) => 23,
                (Kind::Close, false) => 64,
                (Kind::Maximize, false) => 72,
                (Kind::Minimize, false) => 76,
            } + scale;
            // Where the glyph is: a column of four states, the first of them at rest; a pixel
            // around each is not part of it.
            // SAFETY: reads a rectangle of a part of the theme opened above.
            let Ok(cell) = (unsafe { GetThemeRect(theme, part, 0, TMT_ATLASRECT) }) else { continue };
            let (gx0, gy0) = (cell.left + 1, cell.top + 1);
            let (gw, gh) = (cell.right - cell.left - 2, (cell.bottom - cell.top) / 4 - 2);
            // The margins of the button's background part: the close button's, the leftmost
            // button's, or a middle one's; a dark bar has its own.
            let leftmost = buttons.iter().all(|o| o.rect[0] >= b.rect[0]);
            let background = match (b.kind == Kind::Close, leftmost, light) {
                (true, ..) => 7,
                (_, true, true) => 5,
                (_, true, false) => 0x5A,
                (_, false, true) => 3,
                (_, false, false) => 0x58,
            };
            // SAFETY: reads the margins of a part of the theme opened above.
            let m = unsafe { GetThemeMargins(theme, None, background, 0, THEME_PROPERTY_SYMBOL_ID(TMT_CONTENTMARGINS), None) }
                .unwrap_or_default();
            let [l, t, r, bottom] = b.rect;
            let (aw, ah) = ((r - l - m.cxLeftWidth - m.cxRightWidth).max(0), (bottom - t - m.cyTopHeight - m.cyBottomHeight).max(0));
            let x = l + m.cxLeftWidth + ((aw - gw) as f32 * 0.5 + 0.5).floor() as i32;
            let y = t + m.cyTopHeight + ((ah - gh) as f32 * 0.5 + 0.5).floor() as i32;
            for j in 0..gh {
                for i in 0..gw {
                    let (ox, oy) = (x + i, y + j);
                    if ox < 0 || oy < 0 || ox >= width || oy >= rows {
                        continue;
                    }
                    let s = (((gy0 + j) * atlas_width + gx0 + i) * 4) as usize;
                    let Some(src) = px.get(s..s + 4) else { continue };
                    let a = u32::from(src[3]);
                    let o = &mut out[(oy * width + ox) as usize];
                    // The picture is RGBA, not premultiplied; the strip is BGR.
                    for c in 0..3 {
                        o[c] = ((u32::from(src[2 - c]) * a + u32::from(o[c]) * (255 - a) + 127) / 255) as u8;
                    }
                }
            }
        }
        // SAFETY: closes the handle opened above.
        unsafe { CloseThemeData(theme).ok() };
        Ok(out)
    }

    fn format(&self, t: &Text) -> Result<IDWriteTextFormat, String> {
        let face: Vec<u16> = t.face.encode_utf16().chain([0]).collect();
        // SAFETY: DirectWrite calls with a NUL-terminated face name that outlives them.
        unsafe {
            let format = self
                .dw
                .CreateTextFormat(
                    PCWSTR(face.as_ptr()),
                    None,
                    DWRITE_FONT_WEIGHT(t.weight),
                    DWRITE_FONT_STYLE_NORMAL,
                    DWRITE_FONT_STRETCH_NORMAL,
                    t.size,
                    w!("en-us"),
                )
                .map_err(text_error)?;
            format.SetWordWrapping(DWRITE_WORD_WRAPPING_NO_WRAP).map_err(text_error)?;
            Ok(format)
        }
    }

    /// How wide `text` is on one line: more than its box, and it ends in an ellipsis.
    #[doc(hidden)] pub fn width(&self, text: &str, t: &Text) -> Result<f32, String> {
        let format = self.format(t)?;
        let run: Vec<u16> = text.encode_utf16().collect();
        // SAFETY: DirectWrite calls on objects made here.
        unsafe {
            let layout = self.dw.CreateTextLayout(&run, &format, 100_000.0, t.height).map_err(text_error)?;
            let mut m = DWRITE_TEXT_METRICS::default();
            layout.GetMetrics(&mut m).map_err(text_error)?;
            Ok(m.widthIncludingTrailingWhitespace)
        }
    }

    /// How far the ink of `text` reaches past the left edge of its layout box: negative when it
    /// starts inside, by the first letter's side bearing.
    #[doc(hidden)] pub fn overhang(&self, text: &str, t: &Text) -> Result<f32, String> {
        let format = self.format(t)?;
        let run: Vec<u16> = text.encode_utf16().collect();
        // SAFETY: DirectWrite calls on objects made here.
        unsafe {
            let layout = self.dw.CreateTextLayout(&run, &format, t.width.max(0.0), t.height).map_err(text_error)?;
            Ok(layout.GetOverhangMetrics().map_err(text_error)?.left)
        }
    }

    /// `text` in `color` on a `w` x `h` strip filled with `background`, its layout box starting
    /// `origin` pixels into the strip: BGRA rows. What the layout leaves outside its box (an
    /// ellipsis in a box too narrow for one) is drawn as far as the strip goes.
    #[allow(clippy::too_many_arguments)]
    #[doc(hidden)] pub fn text(&self, text: &str, t: &Text, origin: f32, w: i32, h: i32, color: [u8; 3], background: [u8; 3]) -> Result<Vec<u8>, String> {
        if w <= 0 || h <= 0 {
            return Ok(Vec::new());
        }
        let format = self.format(t)?;
        // SAFETY: a memory DC and a DIB section made and freed here; Direct2D draws into the DC
        // while both are alive, and the bits are copied out before they go.
        unsafe {
            let screen = GetDC(None);
            let mem = CreateCompatibleDC(Some(screen));
            let bi = BITMAPINFO {
                bmiHeader: BITMAPINFOHEADER {
                    biSize: size_of::<BITMAPINFOHEADER>() as u32,
                    biWidth: w,
                    biHeight: -h,
                    biPlanes: 1,
                    biBitCount: 32,
                    ..Default::default()
                },
                ..Default::default()
            };
            let mut bits: *mut c_void = null_mut();
            let result = CreateDIBSection(Some(mem), &bi, DIB_RGB_COLORS, &mut bits, None, 0)
                .map_err(text_error)
                .and_then(|bmp| {
                    let old = SelectObject(mem, bmp.into());
                    let drawn = (|| -> windows::core::Result<()> {
                        let props = D2D1_RENDER_TARGET_PROPERTIES {
                            r#type: D2D1_RENDER_TARGET_TYPE_DEFAULT,
                            pixelFormat: D2D1_PIXEL_FORMAT { format: DXGI_FORMAT_B8G8R8A8_UNORM, alphaMode: D2D1_ALPHA_MODE_IGNORE },
                            dpiX: 96.0,
                            dpiY: 96.0,
                            ..Default::default()
                        };
                        let rt = self.d2d.CreateDCRenderTarget(&props)?;
                        rt.BindDC(mem, &RECT { left: 0, top: 0, right: w, bottom: h })?;
                        format.SetParagraphAlignment(DWRITE_PARAGRAPH_ALIGNMENT_CENTER)?;
                        let sign = self.dw.CreateEllipsisTrimmingSign(&format)?;
                        format.SetTrimming(
                            &DWRITE_TRIMMING { granularity: DWRITE_TRIMMING_GRANULARITY_CHARACTER, delimiter: 0, delimiterCount: 0 },
                            &sign,
                        )?;
                        let f = |v: u8| f32::from(v) / 255.0;
                        rt.BeginDraw();
                        rt.Clear(Some(&D2D1_COLOR_F { r: f(background[2]), g: f(background[1]), b: f(background[0]), a: 1.0 }));
                        rt.SetTextAntialiasMode(D2D1_TEXT_ANTIALIAS_MODE_GRAYSCALE);
                        let brush = rt.CreateSolidColorBrush(&D2D1_COLOR_F { r: f(color[2]), g: f(color[1]), b: f(color[0]), a: 1.0 }, None)?;
                        let run: Vec<u16> = text.encode_utf16().collect();
                        let rect = D2D_RECT_F { left: origin, top: 0.0, right: origin + t.width.max(0.0), bottom: t.height };
                        rt.DrawText(&run, &format, &rect, &brush, D2D1_DRAW_TEXT_OPTIONS_NONE, DWRITE_MEASURING_MODE_NATURAL);
                        rt.EndDraw(None, None)
                    })();
                    let out = std::slice::from_raw_parts(bits as *const u8, (w * h * 4) as usize).to_vec();
                    SelectObject(mem, old);
                    DeleteObject(bmp.into()).ok().ok();
                    drawn.map(|()| out).map_err(text_error)
                });
            DeleteDC(mem).ok().ok();
            ReleaseDC(None, screen);
            result
        }
    }
}
