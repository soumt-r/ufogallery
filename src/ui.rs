//! The add-on window: one large photo on top, five thumbnails below with
//! page buttons on either side. Off-screen, flip-model swap chain + Direct2D,
//! Present(0), both hands as separate pointers, act on press, and a redraw
//! only when something changed. Between events the thread sleeps in
//! MsgWaitForMultipleObjects.

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use windows::core::{w, Interface, HSTRING};
use windows::Win32::Foundation::{HANDLE, HMODULE, HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::Graphics::Direct2D::Common::*;
use windows::Win32::Graphics::Direct2D::*;
use windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_HARDWARE;
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Graphics::Dxgi::*;
use windows::Win32::Graphics::Gdi::{BeginPaint, EndPaint, PAINTSTRUCT};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Threading::INFINITE;
use windows::Win32::UI::WindowsAndMessaging::*;

use crate::decode::{self, Done, Job, Size};
use crate::gfx::{self, inside, rect, rgb, rgba, Align, Painter};
use crate::photos::{self, Event, Photo};
use crate::config::Settings;
use crate::{tr, NAME, TITLE};

const WM_MOUSELEAVE: u32 = 0x02A3;
/// Who is pointing: 0 = the PC mouse, 1 = left hand, 2 = right hand.
const POINTERS: usize = 3;
const PER_PAGE: usize = 5;
const TOAST_TIMER: usize = 1;
const TOAST: Duration = Duration::from_millis(1800);
/// Bitmaps kept in memory (on the GPU): large views and thumbnails.
const KEEP_LARGE: usize = 6;
const KEEP_THUMBS: usize = 60;
/// A photo this new when it shows up counts as just taken.
const FRESH_MS: u64 = 60_000;

// ---- layout, in base units (× scale for pixels)
const W: f32 = 1200.0;
const H: f32 = 869.0;
const PAD: f32 = 16.0;
const GAP: f32 = 12.0;
const HEAD_H: f32 = 44.0;
const RADIUS: f32 = 14.0;
const VIEW: D2D_RECT_F = D2D_RECT_F { left: PAD, top: PAD + HEAD_H + GAP, right: W - PAD, bottom: PAD + HEAD_H + GAP + 657.0 };
const STRIP_TOP: f32 = VIEW.bottom + GAP;
const STRIP_H: f32 = 112.0;
const SIDE_W: f32 = 56.0;
const THUMB_GAP: f32 = 10.0;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Hit {
    Thumb(usize),
    Prev,
    Next,
    Viewer,
    Latest,
    Copy,
    Reveal,
}

fn thumb_rect(i: usize) -> D2D_RECT_F {
    let left = PAD + SIDE_W + GAP;
    let tw = (W - 2.0 * left - (PER_PAGE as f32 - 1.0) * THUMB_GAP) / PER_PAGE as f32;
    rect(left + i as f32 * (tw + THUMB_GAP), STRIP_TOP, tw, STRIP_H)
}

fn prev_rect() -> D2D_RECT_F {
    rect(PAD, STRIP_TOP, SIDE_W, STRIP_H)
}

fn next_rect() -> D2D_RECT_F {
    rect(W - PAD - SIDE_W, STRIP_TOP, SIDE_W, STRIP_H)
}

/// Header buttons, right to left.
fn header_buttons(show_latest: bool) -> Vec<(Hit, D2D_RECT_F)> {
    let mut v = Vec::new();
    let mut x = W - PAD - HEAD_H;
    let mut hits = vec![Hit::Reveal, Hit::Copy];
    if show_latest {
        hits.push(Hit::Latest);
    }
    for h in hits {
        v.push((h, rect(x, PAD, HEAD_H, HEAD_H)));
        x -= HEAD_H + GAP;
    }
    v
}

struct Gfx {
    ctx: ID2D1DeviceContext,
    swap: IDXGISwapChain1,
    painter: Painter,
}

struct Cached {
    bmp: Option<ID2D1Bitmap>, // None: it couldn't be decoded
    used: u64,
}

#[derive(Default)]
struct App {
    scale: f32,
    folder: PathBuf,
    photos: Vec<Photo>,
    loaded: bool,
    missing: bool,
    page: usize,
    /// The photo in the large view; None = the newest.
    sel: Option<PathBuf>,
    fresh: HashMap<PathBuf, Instant>,
    cache: HashMap<(PathBuf, Size), Cached>,
    full: HashMap<PathBuf, (u32, u32)>,
    tick: u64,
    asked: Vec<Job>,
    hover: [Option<Hit>; POINTERS],
    pressed: [Option<Hit>; POINTERS],
    wheel: [i32; POINTERS],
    toast: Option<(&'static str, Instant)>,
    dirty: bool,
    gfx: Option<Gfx>,
    hwnd: HWND,
}

thread_local! {
    static ST: RefCell<App> = RefCell::new(App::default());
}

fn pointer_msg() -> u32 {
    static MSG: std::sync::OnceLock<u32> = std::sync::OnceLock::new();
    *MSG.get_or_init(|| unsafe { RegisterWindowMessageW(w!("UFOverlay.Pointer")) })
}

fn xy(lp: LPARAM) -> (i32, i32) {
    ((lp.0 & 0xffff) as i16 as i32, ((lp.0 >> 16) & 0xffff) as i16 as i32)
}

impl App {
    fn pages(&self) -> usize {
        self.photos.len().div_ceil(PER_PAGE).max(1)
    }

    fn sel_index(&self) -> Option<usize> {
        if self.photos.is_empty() {
            return None;
        }
        Some(self.sel.as_ref().and_then(|s| self.photos.iter().position(|p| &p.path == s)).unwrap_or(0))
    }

    fn selected(&self) -> Option<&Photo> {
        self.sel_index().map(|i| &self.photos[i])
    }

    fn hit(&self, x: i32, y: i32) -> Option<Hit> {
        let (x, y) = (x as f32 / self.scale, y as f32 / self.scale);
        for (h, r) in header_buttons(self.show_latest()) {
            if inside(&r, x, y) {
                return Some(h);
            }
        }
        if inside(&VIEW, x, y) {
            return Some(Hit::Viewer);
        }
        if inside(&prev_rect(), x, y) {
            return Some(Hit::Prev);
        }
        if inside(&next_rect(), x, y) {
            return Some(Hit::Next);
        }
        (0..PER_PAGE).find(|&i| inside(&thumb_rect(i), x, y)).map(Hit::Thumb)
    }

    fn show_latest(&self) -> bool {
        self.page > 0 || self.sel_index().unwrap_or(0) > 0
    }

    fn set_page(&mut self, p: usize) {
        let p = p.min(self.pages() - 1);
        if p != self.page {
            self.page = p;
            self.dirty = true;
            self.ask();
        }
    }

    fn select(&mut self, i: usize) {
        if let Some(ph) = self.photos.get(i) {
            self.sel = Some(ph.path.clone());
            self.page = i / PER_PAGE;
            self.dirty = true;
            self.ask();
        }
    }

    fn view_px(&self) -> (u32, u32) {
        (((VIEW.right - VIEW.left) * self.scale).round() as u32, ((VIEW.bottom - VIEW.top) * self.scale).round() as u32)
    }

    fn thumb_px(&self) -> (u32, u32) {
        let r = thumb_rect(0);
        (((r.right - r.left) * self.scale).round() as u32, ((r.bottom - r.top) * self.scale).round() as u32)
    }

    fn is_fresh(&self, p: &Path) -> bool {
        self.fresh.get(p).is_some_and(|t| t.elapsed() < Duration::from_secs(20))
    }

    /// Tell the decoder what's on screen now (and next to it), most wanted first.
    fn ask(&mut self) {
        let mut jobs = Vec::new();
        let (vw, vh) = self.view_px();
        let (tw, th) = self.thumb_px();
        let mut add = |app: &App, i: usize, size: Size| {
            let Some(p) = app.photos.get(i) else { return };
            if app.cache.contains_key(&(p.path.clone(), size)) {
                return;
            }
            let (w, h) = if size == Size::Large { (vw, vh) } else { (tw, th) };
            jobs.push(Job { path: p.path.clone(), size, w, h, fresh: app.is_fresh(&p.path) });
        };
        let sel = self.sel_index();
        if let Some(i) = sel {
            add(self, i, Size::Large);
        }
        let first = self.page * PER_PAGE;
        for i in first..first + PER_PAGE {
            add(self, i, Size::Thumb);
        }
        // Then what a page flip or a wheel step would show next.
        for i in first + PER_PAGE..first + 2 * PER_PAGE {
            add(self, i, Size::Thumb);
        }
        if first > 0 {
            for i in first - PER_PAGE..first {
                add(self, i, Size::Thumb);
            }
        }
        if let Some(i) = sel {
            add(self, i + 1, Size::Large);
            if i > 0 {
                add(self, i - 1, Size::Large);
            }
        }
        if jobs != self.asked {
            self.asked = jobs.clone();
            decode::want(jobs);
        }
    }

    fn forget(&mut self, path: &Path) {
        self.cache.retain(|k, _| !k.0.starts_with(path));
        self.full.retain(|k, _| !k.starts_with(path));
    }

    /// Keep the cache bounded: drop what was used longest ago, never what's on screen.
    fn trim(&mut self) {
        let mut visible: HashSet<PathBuf> = HashSet::new();
        let first = self.page * PER_PAGE;
        for p in self.photos.iter().skip(first).take(PER_PAGE) {
            visible.insert(p.path.clone());
        }
        if let Some(p) = self.selected() {
            visible.insert(p.path.clone());
        }
        for (size, keep) in [(Size::Large, KEEP_LARGE), (Size::Thumb, KEEP_THUMBS)] {
            let mut v: Vec<(u64, PathBuf)> =
                self.cache.iter().filter(|(k, _)| k.1 == size && !visible.contains(&k.0)).map(|(k, c)| (c.used, k.0.clone())).collect();
            let n = self.cache.keys().filter(|k| k.1 == size).count();
            if n <= keep {
                continue;
            }
            v.sort();
            for (_, p) in v.into_iter().take(n - keep) {
                self.cache.remove(&(p, size));
            }
        }
    }

    fn photos_event(&mut self, e: Event) {
        match e {
            Event::All(v) => {
                self.photos = v;
                self.loaded = true;
                self.missing = false;
                let keep: HashSet<&PathBuf> = self.photos.iter().map(|p| &p.path).collect();
                self.cache.retain(|k, _| keep.contains(&k.0));
                if self.sel.as_ref().is_some_and(|s| !keep.contains(s)) {
                    self.sel = None;
                }
                self.page = self.page.min(self.pages() - 1);
            }
            Event::Added(p) => {
                self.photos.retain(|o| o.path != p.path);
                self.forget(&p.path);
                let at = self.photos.iter().position(|o| o.time < p.time).unwrap_or(self.photos.len());
                let fresh = p.time + FRESH_MS >= photos::now_ms();
                if fresh {
                    // Just taken: show it right away, like the screen at a photo studio.
                    self.fresh.insert(p.path.clone(), Instant::now());
                    self.sel = Some(p.path.clone());
                    self.page = 0;
                }
                self.photos.insert(at, p);
                self.loaded = true;
                self.missing = false;
            }
            Event::Removed(path) => {
                self.photos.retain(|o| !o.path.starts_with(&path));
                self.forget(&path);
                if self.sel.as_ref().is_some_and(|s| s.starts_with(&path)) {
                    self.sel = None;
                }
                self.page = self.page.min(self.pages() - 1);
            }
            Event::Missing => {
                self.photos.clear();
                self.cache.clear();
                self.loaded = true;
                self.missing = true;
                self.page = 0;
            }
        }
        self.fresh.retain(|_, t| t.elapsed() < Duration::from_secs(20));
        self.dirty = true;
    }

    fn decoded(&mut self, d: Done) {
        match d {
            Done::Image { path, size, img, full } => {
                self.full.insert(path.clone(), full);
                let Some(g) = self.gfx.as_ref() else { return };
                let bmp = g.painter.bitmap(img.w, img.h, &img.px);
                self.tick += 1;
                if bmp.is_some() {
                    self.cache.insert((path, size), Cached { bmp, used: self.tick });
                }
            }
            Done::Failed { path, size } => {
                self.tick += 1;
                self.cache.insert((path, size), Cached { bmp: None, used: self.tick });
            }
            Done::Clip(list) => self.set_clipboard(list),
            Done::ClipFailed => self.show_toast(tr("복사하지 못했어요", "Couldn't copy")),
        }
        self.dirty = true;
    }

    fn set_clipboard(&mut self, list: Vec<(u32, isize)>) {
        use windows::Win32::System::DataExchange::*;
        unsafe {
            let mut open = false;
            for _ in 0..10 {
                if OpenClipboard(Some(self.hwnd)).is_ok() {
                    open = true;
                    break;
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            if !open {
                list.iter().for_each(|&(_, h)| decode::free(h));
                self.show_toast(tr("복사하지 못했어요", "Couldn't copy"));
                return;
            }
            let _ = EmptyClipboard();
            for (fmt, h) in list {
                if SetClipboardData(fmt, Some(HANDLE(h as _))).is_err() {
                    decode::free(h);
                }
            }
            let _ = CloseClipboard();
        }
        self.show_toast(tr("클립보드에 복사했어요", "Copied to clipboard"));
    }

    fn show_toast(&mut self, s: &'static str) {
        self.toast = Some((s, Instant::now()));
        self.dirty = true;
        unsafe { SetTimer(Some(self.hwnd), TOAST_TIMER, TOAST.as_millis() as u32 + 20, None) };
    }

    fn bmp(&mut self, path: &Path, size: Size) -> Option<Option<ID2D1Bitmap>> {
        self.tick += 1;
        let t = self.tick;
        let c = self.cache.get_mut(&(path.to_path_buf(), size))?;
        c.used = t;
        Some(c.bmp.clone())
    }
}

// ---------------------------------------------------------------- drawing

unsafe fn make_gfx(hwnd: HWND, size: (u32, u32)) -> Option<Gfx> {
    unsafe {
        let mut dev = None;
        D3D11CreateDevice(
            None,
            D3D_DRIVER_TYPE_HARDWARE,
            HMODULE::default(),
            D3D11_CREATE_DEVICE_BGRA_SUPPORT,
            None,
            D3D11_SDK_VERSION,
            Some(&mut dev),
            None,
            None,
        )
        .ok()?;
        let dev: ID3D11Device = dev?;
        let factory: IDXGIFactory2 = CreateDXGIFactory1().ok()?;
        // Flip model: whole frames go to DWM, so the window has content even
        // where no monitor is.
        let desc = DXGI_SWAP_CHAIN_DESC1 {
            Width: size.0,
            Height: size.1,
            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            BufferUsage: DXGI_USAGE_RENDER_TARGET_OUTPUT,
            BufferCount: 2,
            SwapEffect: DXGI_SWAP_EFFECT_FLIP_SEQUENTIAL,
            AlphaMode: DXGI_ALPHA_MODE_IGNORE,
            ..Default::default()
        };
        let swap = factory.CreateSwapChainForHwnd(&dev, hwnd, &desc, None, None).ok()?;
        let d2d: ID2D1Factory1 = D2D1CreateFactory(D2D1_FACTORY_TYPE_SINGLE_THREADED, None).ok()?;
        let ctx = d2d.CreateDevice(&dev.cast::<IDXGIDevice>().ok()?).ok()?.CreateDeviceContext(D2D1_DEVICE_CONTEXT_OPTIONS_NONE).ok()?;
        let surface: IDXGISurface = swap.GetBuffer(0).ok()?;
        let props = D2D1_BITMAP_PROPERTIES1 {
            pixelFormat: D2D1_PIXEL_FORMAT { format: DXGI_FORMAT_B8G8R8A8_UNORM, alphaMode: D2D1_ALPHA_MODE_IGNORE },
            dpiX: 96.0,
            dpiY: 96.0,
            bitmapOptions: D2D1_BITMAP_OPTIONS_TARGET | D2D1_BITMAP_OPTIONS_CANNOT_DRAW,
            ..Default::default()
        };
        let target = ctx.CreateBitmapFromDxgiSurface(&surface, Some(&props)).ok()?;
        ctx.SetTarget(&target);
        ctx.SetDpi(96.0, 96.0);
        let painter = Painter::new(ctx.cast().ok()?);
        Some(Gfx { ctx, swap, painter })
    }
}

fn pixel_size(scale: f32) -> (u32, u32) {
    ((W * scale).round() as u32, (H * scale).round() as u32)
}

fn draw_now() {
    ST.with_borrow_mut(|st| {
        st.dirty = false;
        if st.gfx.is_none() {
            st.gfx = unsafe { make_gfx(st.hwnd, pixel_size(st.scale)) };
            if st.gfx.is_some() {
                // New device: the old bitmaps are gone, decode again.
                st.cache.clear();
                st.asked.clear();
                st.ask();
            }
        }
        let Some(g) = st.gfx.take() else { return };
        let ok = unsafe { render(st, &g) };
        if ok {
            st.gfx = Some(g);
            st.trim();
        } else {
            st.dirty = true; // device lost: rebuild on the next frame
        }
    });
}

/// "2026-12-08 21:03:45": from a VRChat file name, else the file time.
fn when(p: &Photo) -> String {
    let name = p.path.file_stem().and_then(|s| s.to_str()).unwrap_or("");
    // VRChat_2026-12-08_21-03-45.123_3840x2160
    if let Some(rest) = name.strip_prefix("VRChat_") {
        let b = rest.as_bytes();
        if b.len() >= 19 && b[4] == b'-' && b[10] == b'_' && b[13] == b'-' && b[16] == b'-' {
            return format!("{} {}:{}:{}", &rest[..10], &rest[11..13], &rest[14..16], &rest[17..19]);
        }
    }
    use windows::Win32::Foundation::{FILETIME, SYSTEMTIME};
    use windows::Win32::System::Time::{FileTimeToSystemTime, SystemTimeToTzSpecificLocalTime};
    let t = p.time * 10_000 + 116_444_736_000_000_000;
    let ft = FILETIME { dwLowDateTime: t as u32, dwHighDateTime: (t >> 32) as u32 };
    let (mut utc, mut l) = (SYSTEMTIME::default(), SYSTEMTIME::default());
    unsafe {
        if FileTimeToSystemTime(&ft, &mut utc).is_err() || SystemTimeToTzSpecificLocalTime(None, &utc, &mut l).is_err() {
            return String::new();
        }
    }
    format!("{:04}-{:02}-{:02} {:02}:{:02}:{:02}", l.wYear, l.wMonth, l.wDay, l.wHour, l.wMinute, l.wSecond)
}

fn button(p: &Painter, r: D2D_RECT_F, g: char, hover: bool, down: bool, enabled: bool, big: bool) {
    let surf = if !enabled {
        gfx::BG
    } else if down {
        gfx::SURFACE_3
    } else if hover {
        gfx::SURFACE_2
    } else {
        gfx::SURFACE_1
    };
    p.fill(r, 12.0, rgb(surf));
    p.hairline(r, 12.0);
    let c = if !enabled {
        gfx::TEXT_3
    } else if hover {
        gfx::TEXT
    } else {
        gfx::TEXT_2
    };
    p.glyph(g, if big { &p.f.icon_lg } else { &p.f.icon }, r, rgb(c));
    if hover && enabled {
        p.ring(r, 12.0, gfx::TEXT);
    }
}

unsafe fn render(st: &mut App, g: &Gfx) -> bool {
    unsafe {
        g.ctx.BeginDraw();
        g.ctx.SetTransform(&gfx::scale_matrix(st.scale, 0.0, 0.0));
        g.ctx.Clear(Some(&rgb(gfx::BG)));
    }
    let p = &g.painter;
    let (hover, pressed) = (st.hover, st.pressed);
    let hov = |h: Hit| hover.contains(&Some(h));
    let down = |h: Hit| pressed.contains(&Some(h));
    let have = st.selected().is_some();

    // ---- header: when it was taken, its size, the page, actions
    let buttons = header_buttons(st.show_latest());
    let right_end = buttons.last().map(|b| b.1.left).unwrap_or(W - PAD) - GAP;
    let page_r = rect(right_end - 110.0, PAD, 110.0, HEAD_H);
    if !st.photos.is_empty() {
        let s = format!("{} / {}", st.page + 1, st.pages());
        p.text(&s, &p.f.callout, page_r, rgb(gfx::TEXT_2), Align::Right);
    }
    let (title, meta) = if let Some(ph) = st.selected() {
        let meta = match st.full.get(&ph.path) {
            Some((w, h)) => format!("{w} × {h}"),
            None => String::new(),
        };
        (when(ph), meta)
    } else if !st.loaded {
        (tr("불러오는 중…", "Loading…").to_string(), String::new())
    } else if st.missing {
        (tr("사진 폴더가 없어요", "Photo folder not found").to_string(), st.folder.display().to_string())
    } else {
        (tr("아직 사진이 없어요", "No photos yet").to_string(), st.folder.display().to_string())
    };
    let tl = PAD + 4.0;
    let title_w = if have { 190.0 } else { 260.0 };
    p.text(&title, &p.f.title, rect(tl, PAD, title_w, HEAD_H), rgb(gfx::TEXT), Align::Left);
    let ml = tl + title_w + GAP;
    let toast = st.toast.filter(|t| t.1.elapsed() < TOAST).map(|t| t.0);
    let (mtext, mcol) = match toast {
        Some(t) => (t.to_string(), gfx::TEXT),
        None => (meta, gfx::TEXT_2),
    };
    p.text(&mtext, &p.f.callout, rect(ml, PAD, page_r.left - ml - GAP, HEAD_H), rgb(mcol), Align::Left);
    for (h, r) in &buttons {
        let g = match h {
            Hit::Reveal => '\u{E838}', // FolderOpen
            Hit::Copy => '\u{E8C8}',   // Copy
            _ => '\u{E892}',           // Previous (to the newest)
        };
        button(p, *r, g, hov(*h), down(*h), have, false);
    }

    // ---- the large view
    p.fill(VIEW, RADIUS, rgb(gfx::SURFACE_1));
    if let Some(path) = st.selected().map(|ph| ph.path.clone()) {
        match st.bmp(&path, Size::Large) {
            Some(Some(b)) => p.photo(&b, VIEW, RADIUS, false),
            Some(None) => p.glyph('\u{E783}', &p.f.icon_lg, VIEW, rgb(gfx::TEXT_3)), // Error
            // Not decoded yet: the thumbnail, stretched, if we have it.
            None => match st.bmp(&path, Size::Thumb) {
                Some(Some(b)) => p.photo(&b, VIEW, RADIUS, false),
                _ => p.glyph('\u{E91B}', &p.f.icon_lg, VIEW, rgb(gfx::TEXT_3)), // Photo
            },
        }
    } else {
        p.glyph('\u{E722}', &p.f.icon_lg, VIEW, rgb(gfx::TEXT_3)); // Camera
    }
    p.hairline(VIEW, RADIUS);

    // ---- the strip
    let pages = st.pages();
    button(p, prev_rect(), '\u{E76B}', hov(Hit::Prev), down(Hit::Prev), st.page > 0, true);
    button(p, next_rect(), '\u{E76C}', hov(Hit::Next), down(Hit::Next), st.page + 1 < pages, true);
    let sel = st.sel_index();
    for i in 0..PER_PAGE {
        let idx = st.page * PER_PAGE + i;
        let r = thumb_rect(i);
        let Some(path) = st.photos.get(idx).map(|ph| ph.path.clone()) else {
            p.fill(r, 10.0, rgba(0xffffff, 0.02));
            continue;
        };
        p.fill(r, 10.0, rgb(gfx::SURFACE_1));
        match st.bmp(&path, Size::Thumb) {
            Some(Some(b)) => p.photo(&b, r, 10.0, true),
            Some(None) => p.glyph('\u{E783}', &p.f.icon, r, rgb(gfx::TEXT_3)),
            None => {}
        }
        p.hairline(r, 10.0);
        let h = Hit::Thumb(i);
        if sel == Some(idx) {
            p.ring(r, 10.0, gfx::TEXT);
        } else if hov(h) {
            p.ring(r, 10.0, gfx::TEXT_2);
        }
        if down(h) {
            p.fill(r, 10.0, rgba(0x000000, 0.25));
        }
    }

    unsafe {
        if g.ctx.EndDraw(None, None).is_err() {
            return false;
        }
        // Don't wait for vblank: the message thread must stay free for input.
        g.swap.Present(0, DXGI_PRESENT(0)).is_ok()
    }
}

// ---------------------------------------------------------------- input

fn reveal(path: PathBuf) {
    // Explorer can take a moment to answer: not on the UI thread.
    std::thread::spawn(move || unsafe {
        use windows::Win32::System::Com::*;
        use windows::Win32::UI::Shell::*;
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        let pidl = ILCreateFromPathW(&HSTRING::from(path.as_os_str()));
        if !pidl.is_null() {
            let _ = SHOpenFolderAndSelectItems(pidl, None, 0);
            ILFree(Some(pidl));
        }
    });
}

fn on_down(p: usize, x: i32, y: i32) {
    ST.with_borrow_mut(|st| {
        let h = st.hit(x, y);
        st.pressed[p] = h;
        st.dirty = true;
        let sel_path = st.selected().map(|ph| ph.path.clone());
        // Act on press: the trigger pull is when people expect a reaction.
        match h {
            Some(Hit::Thumb(i)) => {
                let idx = st.page * PER_PAGE + i;
                if idx < st.photos.len() {
                    st.select(idx);
                }
            }
            Some(Hit::Prev) => st.set_page(st.page.saturating_sub(1)),
            Some(Hit::Next) => st.set_page(st.page + 1),
            Some(Hit::Latest) => {
                st.sel = None;
                st.page = 0;
                st.ask();
            }
            Some(Hit::Copy) => {
                if let Some(path) = sel_path {
                    decode::copy(path);
                }
            }
            Some(Hit::Reveal) => {
                if let Some(path) = sel_path {
                    reveal(path);
                }
            }
            Some(Hit::Viewer) | None => {}
        }
    });
}

fn on_up(p: usize) {
    ST.with_borrow_mut(|st| {
        st.pressed[p] = None;
        st.dirty = true;
    });
}

fn on_move(p: usize, x: i32, y: i32) {
    ST.with_borrow_mut(|st| {
        let h = st.hit(x, y);
        if std::mem::replace(&mut st.hover[p], h) != h {
            st.wheel[p] = 0;
            st.dirty = true;
        }
    });
}

fn on_leave(p: usize) {
    ST.with_borrow_mut(|st| {
        st.hover[p] = None;
        st.pressed[p] = None;
        st.wheel[p] = 0;
        st.dirty = true;
    });
}

/// Smooth wheel deltas add up; one step per 120. Over the large view the
/// wheel steps through photos, over the strip it flips pages. Up = newer.
fn on_wheel(p: usize, d: i32) {
    ST.with_borrow_mut(|st| {
        st.wheel[p] += d;
        let steps = st.wheel[p] / 120;
        if steps == 0 {
            return;
        }
        st.wheel[p] -= steps * 120;
        match st.hover[p] {
            Some(Hit::Viewer) => {
                if let Some(i) = st.sel_index() {
                    let to = (i as i64 - steps as i64).clamp(0, st.photos.len() as i64 - 1) as usize;
                    st.select(to);
                }
            }
            Some(Hit::Thumb(_) | Hit::Prev | Hit::Next) => {
                let to = (st.page as i64 - steps as i64).max(0) as usize;
                st.set_page(to);
            }
            _ => {}
        }
    });
}

unsafe extern "system" fn proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match msg {
        WM_PAINT => {
            let mut ps = PAINTSTRUCT::default();
            unsafe { BeginPaint(hwnd, &mut ps) };
            ST.with_borrow_mut(|st| st.dirty = true);
            let _ = unsafe { EndPaint(hwnd, &ps) };
            LRESULT(0)
        }
        WM_LBUTTONDOWN | WM_RBUTTONDOWN => {
            let (x, y) = xy(lp);
            on_down(0, x, y);
            LRESULT(0)
        }
        WM_LBUTTONUP | WM_RBUTTONUP => {
            on_up(0);
            LRESULT(0)
        }
        WM_MOUSEMOVE => {
            let (x, y) = xy(lp);
            on_move(0, x, y);
            LRESULT(0)
        }
        WM_MOUSELEAVE => {
            on_leave(0);
            LRESULT(0)
        }
        WM_MOUSEWHEEL => {
            on_wheel(0, ((wp.0 >> 16) & 0xffff) as i16 as i32);
            LRESULT(0)
        }
        WM_TIMER => {
            let _ = unsafe { KillTimer(Some(hwnd), wp.0) };
            ST.with_borrow_mut(|st| {
                st.toast = None;
                st.dirty = true;
            });
            LRESULT(0)
        }
        WM_MOUSEACTIVATE => LRESULT(MA_NOACTIVATE as isize),
        WM_DESTROY => {
            unsafe { PostQuitMessage(0) };
            LRESULT(0)
        }
        photos::WM_PHOTOS => {
            ST.with_borrow_mut(|st| {
                for e in photos::take_events() {
                    st.photos_event(e);
                }
                st.ask();
            });
            LRESULT(0)
        }
        decode::WM_DECODED => {
            ST.with_borrow_mut(|st| {
                for d in decode::take_done() {
                    st.decoded(d);
                }
                st.ask();
            });
            LRESULT(0)
        }
        m if m == pointer_msg() => {
            let p = 1 + (wp.0 & 0xf).min(1);
            let (x, y) = xy(lp);
            match (wp.0 >> 4) & 0xf {
                1 => on_move(p, x, y),
                2 => {
                    on_move(p, x, y);
                    on_down(p, x, y)
                }
                3 => on_up(p),
                4 => on_wheel(p, ((wp.0 >> 16) & 0xffff) as i16 as i32),
                5 => on_leave(p),
                _ => {}
            }
            LRESULT(0)
        }
        _ => unsafe { DefWindowProcW(hwnd, msg, wp, lp) },
    }
}

pub fn run(s: Settings, onscreen: bool) {
    unsafe {
        let inst = GetModuleHandleW(None).unwrap();
        let class = HSTRING::from(format!("UFOverlay.Addon.{NAME}"));
        let wc = WNDCLASSW {
            lpfnWndProc: Some(proc),
            hInstance: inst.into(),
            lpszClassName: windows::core::PCWSTR(class.as_ptr()),
            hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
            ..Default::default()
        };
        RegisterClassW(&wc);

        let (w, h) = pixel_size(s.scale);
        // Just past the right edge of the whole virtual desktop.
        let right = GetSystemMetrics(SM_XVIRTUALSCREEN) + GetSystemMetrics(SM_CXVIRTUALSCREEN);
        let (x, y) = if onscreen { (100, 100) } else { (right + 200, GetSystemMetrics(SM_YVIRTUALSCREEN) + 100) };
        let ex = WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE;
        let title = HSTRING::from(if cfg!(debug_assertions) { format!("{TITLE} (dev)") } else { TITLE.to_string() });
        let hwnd = CreateWindowExW(ex, &class, &title, WS_POPUP | WS_VISIBLE, x, y, w as i32, h as i32, None, None, Some(inst.into()), None)
            .expect("CreateWindowExW");
        // Both hands as separate pointers (UFOverlay.Pointer messages).
        let _ = SetPropW(hwnd, w!("UFOverlay.Pointer"), Some(HANDLE(1 as _)));

        ST.with_borrow_mut(|st| {
            st.hwnd = hwnd;
            st.scale = s.scale;
            st.folder = s.folder.clone();
        });
        decode::start(hwnd);
        photos::start(s.folder, s.ignore, hwnd);
        draw_now(); // first frame: no WM_PAINT ever comes off-screen

        let mut msg = MSG::default();
        'run: loop {
            let _ = MsgWaitForMultipleObjects(None, false, INFINITE, QS_ALLINPUT);
            // Handle everything queued, then draw at most once.
            while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                if msg.message == WM_QUIT {
                    break 'run;
                }
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
            if ST.with_borrow(|st| st.dirty) {
                draw_now();
            }
        }
    }
}
