//! Direct2D drawing helpers: dark tokens, fonts, shapes, text, photos.

use windows::core::{w, BOOL, PCWSTR};
use windows::Win32::Graphics::Direct2D::Common::*;
use windows::Win32::Graphics::Direct2D::*;
use windows::Win32::Graphics::DirectWrite::*;
use windows_numerics::Matrix3x2;

pub const BG: u32 = 0x0b0b0c;
pub const SURFACE_1: u32 = 0x18181a;
pub const SURFACE_2: u32 = 0x1f1f22;
pub const SURFACE_3: u32 = 0x27272b;
pub const TEXT: u32 = 0xf5f5f7;
pub const TEXT_2: u32 = 0x9a9aa0;
pub const TEXT_3: u32 = 0x5c5c62;
pub const HAIRLINE_A: f32 = 0x0f as f32 / 255.0;

pub fn rgb(c: u32) -> D2D1_COLOR_F {
    rgba(c, 1.0)
}

pub fn rgba(c: u32, a: f32) -> D2D1_COLOR_F {
    let f = |s: u32| ((c >> s) & 0xff) as f32 / 255.0;
    D2D1_COLOR_F { r: f(16), g: f(8), b: f(0), a }
}

pub fn rect(l: f32, t: f32, w: f32, h: f32) -> D2D_RECT_F {
    D2D_RECT_F { left: l, top: t, right: l + w, bottom: t + h }
}

pub fn inside(r: &D2D_RECT_F, x: f32, y: f32) -> bool {
    x >= r.left && x < r.right && y >= r.top && y < r.bottom
}

pub fn inset(r: D2D_RECT_F, d: f32) -> D2D_RECT_F {
    D2D_RECT_F { left: r.left + d, top: r.top + d, right: r.right - d, bottom: r.bottom - d }
}

/// Straight mix of two colors, `t` from 0 (a) to 1 (b).
pub fn mix(a: u32, b: u32, t: f32, alpha: f32) -> D2D1_COLOR_F {
    let (x, y) = (rgb(a), rgb(b));
    let t = t.clamp(0.0, 1.0);
    D2D1_COLOR_F { r: x.r + (y.r - x.r) * t, g: x.g + (y.g - x.g) * t, b: x.b + (y.b - x.b) * t, a: alpha }
}

pub fn offset(r: D2D_RECT_F, dx: f32, dy: f32) -> D2D_RECT_F {
    D2D_RECT_F { left: r.left + dx, top: r.top + dy, right: r.right + dx, bottom: r.bottom + dy }
}

/// `r` scaled by `k` around its middle.
pub fn grow(r: D2D_RECT_F, k: f32) -> D2D_RECT_F {
    let (cx, cy) = ((r.left + r.right) / 2.0, (r.top + r.bottom) / 2.0);
    let (hw, hh) = ((r.right - r.left) * k / 2.0, (r.bottom - r.top) * k / 2.0);
    D2D_RECT_F { left: cx - hw, top: cy - hh, right: cx + hw, bottom: cy + hh }
}

pub fn scale_matrix(s: f32, dx: f32, dy: f32) -> Matrix3x2 {
    Matrix3x2 { M11: s, M12: 0.0, M21: 0.0, M22: s, M31: dx, M32: dy }
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().collect()
}

unsafe fn pick_family(dw: &IDWriteFactory, names: &[PCWSTR]) -> PCWSTR {
    let mut coll = None;
    if unsafe { dw.GetSystemFontCollection(&mut coll, false) }.is_ok() {
        if let Some(coll) = coll {
            for &n in names {
                let (mut idx, mut found) = (0u32, BOOL(0));
                if unsafe { coll.FindFamilyName(n, &mut idx, &mut found) }.is_ok() && found.as_bool() {
                    return n;
                }
            }
        }
    }
    *names.last().unwrap()
}

fn format(dw: &IDWriteFactory, family: PCWSTR, weight: i32, size: f32) -> IDWriteTextFormat {
    let locale = if crate::korean() { w!("ko-KR") } else { w!("en-US") };
    unsafe {
        let f = dw
            .CreateTextFormat(family, None, DWRITE_FONT_WEIGHT(weight), DWRITE_FONT_STYLE_NORMAL, DWRITE_FONT_STRETCH_NORMAL, size, locale)
            .expect("CreateTextFormat");
        let _ = f.SetWordWrapping(DWRITE_WORD_WRAPPING_NO_WRAP);
        let _ = f.SetParagraphAlignment(DWRITE_PARAGRAPH_ALIGNMENT_CENTER);
        let trim = DWRITE_TRIMMING { granularity: DWRITE_TRIMMING_GRANULARITY_CHARACTER, delimiter: 0, delimiterCount: 0 };
        if let Ok(sign) = dw.CreateEllipsisTrimmingSign(&f) {
            let _ = f.SetTrimming(&trim, &sign);
        }
        f
    }
}

pub struct Fonts {
    pub title: IDWriteTextFormat,
    pub callout: IDWriteTextFormat,
    pub icon: IDWriteTextFormat,
    pub icon_lg: IDWriteTextFormat,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Align {
    Left,
    Center,
    Right,
}

pub struct Painter {
    pub rt: ID2D1RenderTarget,
    pub brush: ID2D1SolidColorBrush,
    pub f: Fonts,
}

impl Painter {
    pub fn new(rt: ID2D1RenderTarget) -> Painter {
        unsafe {
            rt.SetTextAntialiasMode(D2D1_TEXT_ANTIALIAS_MODE_GRAYSCALE);
            let brush = rt.CreateSolidColorBrush(&rgb(TEXT), None).expect("brush");
            let dw: IDWriteFactory = DWriteCreateFactory(DWRITE_FACTORY_TYPE_SHARED).expect("DWriteCreateFactory");
            let sans = pick_family(&dw, &[w!("Pretendard JP"), w!("Pretendard"), w!("Segoe UI")]);
            let icons = pick_family(&dw, &[w!("Segoe Fluent Icons"), w!("Segoe MDL2 Assets")]);
            let f = Fonts {
                title: format(&dw, sans, 600, 17.0),
                callout: format(&dw, sans, 400, 15.0),
                icon: format(&dw, icons, 400, 18.0),
                icon_lg: format(&dw, icons, 400, 22.0),
            };
            Painter { rt, brush, f }
        }
    }

    fn color(&self, c: D2D1_COLOR_F) {
        unsafe { self.brush.SetColor(&c) };
    }

    pub fn fill(&self, r: D2D_RECT_F, radius: f32, c: D2D1_COLOR_F) {
        self.color(c);
        unsafe { self.rt.FillRoundedRectangle(&D2D1_ROUNDED_RECT { rect: r, radiusX: radius, radiusY: radius }, &self.brush) };
    }

    pub fn stroke(&self, r: D2D_RECT_F, radius: f32, c: D2D1_COLOR_F, width: f32) {
        self.color(c);
        unsafe { self.rt.DrawRoundedRectangle(&D2D1_ROUNDED_RECT { rect: r, radiusX: radius, radiusY: radius }, &self.brush, width, None) };
    }

    /// The 1px inner hairline every surface has.
    pub fn hairline(&self, r: D2D_RECT_F, radius: f32, alpha: f32) {
        self.stroke(inset(r, 0.5), radius - 0.5, rgba(0xffffff, HAIRLINE_A * alpha), 1.0);
    }

    /// Focus / selection ring: 2px, 3px away from the shape.
    pub fn ring(&self, r: D2D_RECT_F, radius: f32, c: u32, alpha: f32) {
        if alpha > 0.01 {
            self.stroke(inset(r, -3.0), radius + 3.0, rgba(c, alpha), 2.0);
        }
    }

    pub fn clip(&self, r: D2D_RECT_F) {
        unsafe { self.rt.PushAxisAlignedClip(&r, D2D1_ANTIALIAS_MODE_ALIASED) };
    }

    pub fn unclip(&self) {
        unsafe { self.rt.PopAxisAlignedClip() };
    }

    pub fn text(&self, s: &str, fmt: &IDWriteTextFormat, r: D2D_RECT_F, c: D2D1_COLOR_F, align: Align) {
        if s.is_empty() {
            return;
        }
        unsafe {
            let _ = fmt.SetTextAlignment(match align {
                Align::Left => DWRITE_TEXT_ALIGNMENT_LEADING,
                Align::Center => DWRITE_TEXT_ALIGNMENT_CENTER,
                Align::Right => DWRITE_TEXT_ALIGNMENT_TRAILING,
            });
            self.color(c);
            self.rt.DrawText(&wide(s), fmt, &r, &self.brush, D2D1_DRAW_TEXT_OPTIONS_CLIP, DWRITE_MEASURING_MODE_NATURAL);
        }
    }

    pub fn glyph(&self, g: char, fmt: &IDWriteTextFormat, r: D2D_RECT_F, c: D2D1_COLOR_F) {
        self.text(&g.to_string(), fmt, r, c, Align::Center);
    }

    /// Pixels (32bpp premultiplied BGRA) as a bitmap on this device.
    pub fn bitmap(&self, w: u32, h: u32, px: &[u8]) -> Option<ID2D1Bitmap> {
        let props = D2D1_BITMAP_PROPERTIES {
            pixelFormat: D2D1_PIXEL_FORMAT {
                format: windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM,
                alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED,
            },
            dpiX: 96.0,
            dpiY: 96.0,
        };
        unsafe { self.rt.CreateBitmap(D2D_SIZE_U { width: w, height: h }, Some(px.as_ptr() as _), w * 4, &props).ok() }
    }

    /// Draw `b` into the rounded rect `r`: `cover` fills it (middle cropped),
    /// otherwise it fits inside and only the picture itself is rounded.
    pub fn photo(&self, b: &ID2D1Bitmap, r: D2D_RECT_F, radius: f32, cover: bool, opacity: f32) {
        if opacity <= 0.003 {
            return;
        }
        unsafe {
            let s = b.GetSize();
            let (rw, rh) = (r.right - r.left, r.bottom - r.top);
            let k = if cover { (rw / s.width).max(rh / s.height) } else { (rw / s.width).min(rh / s.height) };
            let (w, h) = (s.width * k, s.height * k);
            let (x, y) = (r.left + (rw - w) / 2.0, r.top + (rh - h) / 2.0);
            let area = if cover { r } else { rect(x, y, w, h) };
            let bp = D2D1_BITMAP_BRUSH_PROPERTIES {
                extendModeX: D2D1_EXTEND_MODE_CLAMP,
                extendModeY: D2D1_EXTEND_MODE_CLAMP,
                interpolationMode: D2D1_BITMAP_INTERPOLATION_MODE_LINEAR,
            };
            let bt = D2D1_BRUSH_PROPERTIES { opacity: opacity.min(1.0), transform: scale_matrix(k, x, y) };
            if let Ok(brush) = self.rt.CreateBitmapBrush(b, Some(&bp), Some(&bt)) {
                self.rt.FillRoundedRectangle(&D2D1_ROUNDED_RECT { rect: area, radiusX: radius, radiusY: radius }, &brush);
            }
        }
    }
}
