//! One low-priority worker thread that decodes photos with WIC, scaled down
//! to the size they are shown at, and prepares clipboard copies. The UI
//! replaces the queue whenever what's on screen changes, so stale work is
//! dropped; one decode serves both the large view and the thumbnail.

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::{Condvar, Mutex};
use std::time::{Duration, Instant};

use windows::core::{Interface, HSTRING};
use windows::Win32::Foundation::{GlobalFree, GENERIC_READ, HGLOBAL, HWND, LPARAM, WPARAM};
use windows::Win32::Graphics::Imaging::*;
use windows::Win32::System::Com::{CoCreateInstance, CoInitializeEx, CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED};
use windows::Win32::System::Memory::{GlobalAlloc, GlobalLock, GlobalUnlock, GMEM_MOVEABLE};
use windows::Win32::UI::WindowsAndMessaging::PostMessageW;

pub const WM_DECODED: u32 = 0x8000 + 2; // WM_APP + 2

#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum Size {
    /// Fits inside (w, h).
    Large,
    /// Covers (w, h); the UI crops the middle.
    Thumb,
}

#[derive(Clone, PartialEq, Debug)]
pub struct Job {
    pub path: PathBuf,
    pub size: Size,
    pub w: u32,
    pub h: u32,
    /// Just taken: VRChat may still be writing it, so retry for a while.
    pub fresh: bool,
}

pub struct Image {
    pub w: u32,
    pub h: u32,
    /// 32bpp premultiplied BGRA, w * 4 per row.
    pub px: Vec<u8>,
}

pub enum Done {
    Image { path: PathBuf, size: Size, img: Image, full: (u32, u32) },
    Failed { path: PathBuf, size: Size },
    /// Clipboard formats ready to hand to SetClipboardData (format, HGLOBAL).
    Clip(Vec<(u32, isize)>),
    ClipFailed,
}

struct Shared {
    queue: VecDeque<Job>,
    busy: Option<PathBuf>,
    /// The UI still wants the photo being decoded (it may have paged away).
    busy_wanted: bool,
    copy: Option<PathBuf>,
    out: Vec<Done>,
    hwnd: isize,
}

static Q: Mutex<Shared> = Mutex::new(Shared { queue: VecDeque::new(), busy: None, busy_wanted: false, copy: None, out: Vec::new(), hwnd: 0 });
static WAKE: Condvar = Condvar::new();

pub fn take_done() -> Vec<Done> {
    std::mem::take(&mut Q.lock().unwrap().out)
}

/// What should be decoded now, most wanted first. Replaces the old queue.
pub fn want(jobs: Vec<Job>) {
    let mut q = Q.lock().unwrap();
    let busy = q.busy.clone();
    q.busy_wanted = jobs.iter().any(|j| Some(&j.path) == busy.as_ref());
    q.queue = jobs.into_iter().filter(|j| Some(&j.path) != busy.as_ref()).collect();
    WAKE.notify_one();
}

/// Put this photo on the clipboard (ahead of any decoding).
pub fn copy(path: PathBuf) {
    let mut q = Q.lock().unwrap();
    q.copy = Some(path);
    WAKE.notify_one();
}

fn post(d: Done) {
    let mut q = Q.lock().unwrap();
    q.out.push(d);
    let hwnd = q.hwnd;
    drop(q);
    unsafe {
        let _ = PostMessageW(Some(HWND(hwnd as _)), WM_DECODED, WPARAM(0), LPARAM(0));
    }
}

pub fn start(hwnd: HWND) {
    Q.lock().unwrap().hwnd = hwnd.0 as isize;
    std::thread::spawn(|| {
        unsafe {
            use windows::Win32::System::Threading::*;
            // Lowest CPU, I/O and memory priority: VRChat comes first.
            let _ = SetThreadPriority(GetCurrentThread(), THREAD_MODE_BACKGROUND_BEGIN);
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        }
        let Ok(wic) = (unsafe { CoCreateInstance::<_, IWICImagingFactory>(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER) }) else {
            return;
        };
        loop {
            enum Work {
                Copy(PathBuf),
                Decode(Vec<Job>),
            }
            let work = {
                let mut q = Q.lock().unwrap();
                loop {
                    if let Some(p) = q.copy.take() {
                        break Work::Copy(p);
                    }
                    if let Some(j) = q.queue.pop_front() {
                        // Every size wanted for this photo, from one decode.
                        let mut jobs = vec![j.clone()];
                        q.queue.retain(|o| {
                            if o.path == j.path {
                                jobs.push(o.clone());
                                false
                            } else {
                                true
                            }
                        });
                        q.busy = Some(j.path.clone());
                        q.busy_wanted = true;
                        break Work::Decode(jobs);
                    }
                    q = WAKE.wait(q).unwrap();
                }
            };
            match work {
                Work::Copy(p) => post(match clip(&wic, &p) {
                    Some(v) => Done::Clip(v),
                    None => Done::ClipFailed,
                }),
                Work::Decode(jobs) => {
                    decode_jobs(&wic, &jobs);
                    Q.lock().unwrap().busy = None;
                }
            }
        }
    });
}

/// Whether the UI still wants something for `path` (it may have moved on).
fn still_wanted() -> bool {
    Q.lock().unwrap().busy_wanted
}

fn decode_jobs(wic: &IWICImagingFactory, jobs: &[Job]) {
    let fresh = jobs.iter().any(|j| j.fresh);
    let until = Instant::now() + Duration::from_secs(if fresh { 15 } else { 0 });
    loop {
        match decode(wic, jobs) {
            Some(list) => {
                for d in list {
                    post(d);
                }
                return;
            }
            // Still being written (locked or cut short): try again shortly.
            None if Instant::now() < until && still_wanted() => std::thread::sleep(Duration::from_millis(150)),
            None => {
                for j in jobs {
                    post(Done::Failed { path: j.path.clone(), size: j.size });
                }
                return;
            }
        }
    }
}

fn open(wic: &IWICImagingFactory, path: &Path) -> Option<(IWICBitmapFrameDecode, u32, u32)> {
    unsafe {
        let dec = wic.CreateDecoderFromFilename(&HSTRING::from(path.as_os_str()), None, GENERIC_READ, WICDecodeMetadataCacheOnDemand).ok()?;
        let frame = dec.GetFrame(0).ok()?;
        let (mut w, mut h) = (0u32, 0u32);
        frame.GetSize(&mut w, &mut h).ok()?;
        (w > 0 && h > 0).then_some((frame, w, h))
    }
}

/// Target pixel size for one job, never larger than the photo.
fn fit(j: &Job, w: u32, h: u32) -> (u32, u32) {
    let (sx, sy) = (j.w as f64 / w as f64, j.h as f64 / h as f64);
    let k = match j.size {
        Size::Large => sx.min(sy),
        Size::Thumb => sx.max(sy),
    }
    .min(1.0);
    (((w as f64 * k).round() as u32).max(1), ((h as f64 * k).round() as u32).max(1))
}

fn pixels(src: &IWICBitmapSource, w: u32, h: u32) -> Option<Vec<u8>> {
    let mut px = vec![0u8; (w * h * 4) as usize];
    unsafe { src.CopyPixels(std::ptr::null(), w * 4, &mut px).ok()? };
    Some(px)
}

fn scaled(wic: &IWICImagingFactory, src: &IWICBitmapSource, w: u32, h: u32) -> Option<IWICBitmapSource> {
    unsafe {
        let sc = wic.CreateBitmapScaler().ok()?;
        sc.Initialize(src, w, h, WICBitmapInterpolationModeFant).ok()?;
        sc.cast().ok()
    }
}

fn decode(wic: &IWICImagingFactory, jobs: &[Job]) -> Option<Vec<Done>> {
    let (frame, fw, fh) = open(wic, &jobs[0].path)?;
    // Decode once, at the biggest size any job wants; derive the rest from it.
    let mut sizes: Vec<(usize, (u32, u32))> = jobs.iter().enumerate().map(|(i, j)| (i, fit(j, fw, fh))).collect();
    sizes.sort_by_key(|s| std::cmp::Reverse(s.1 .0 * s.1 .1));
    let (bw, bh) = sizes[0].1;
    let px = unsafe {
        let conv = wic.CreateFormatConverter().ok()?;
        let src: IWICBitmapSource = frame.cast().ok()?;
        let src = if (bw, bh) == (fw, fh) { src } else { scaled(wic, &src, bw, bh)? };
        conv.Initialize(&src, &GUID_WICPixelFormat32bppPBGRA, WICBitmapDitherTypeNone, None, 0.0, WICBitmapPaletteTypeCustom).ok()?;
        pixels(&conv.cast().ok()?, bw, bh)?
    };
    let mut out = Vec::new();
    let mut base: Option<IWICBitmap> = None;
    for &(i, (w, h)) in &sizes {
        let j = &jobs[i];
        let img = if (w, h) == (bw, bh) {
            Image { w, h, px: px.clone() }
        } else {
            let b = match &base {
                Some(b) => b.clone(),
                None => {
                    let b = unsafe { wic.CreateBitmapFromMemory(bw, bh, &GUID_WICPixelFormat32bppPBGRA, bw * 4, &px).ok()? };
                    base = Some(b.clone());
                    b
                }
            };
            let s = scaled(wic, &b.cast().ok()?, w, h)?;
            Image { w, h, px: pixels(&s, w, h)? }
        };
        out.push(Done::Image { path: j.path.clone(), size: j.size, img, full: (fw, fh) });
    }
    Some(out)
}

// ---------------------------------------------------------------- clipboard

fn global(bytes: &[u8]) -> Option<isize> {
    unsafe {
        let h = GlobalAlloc(GMEM_MOVEABLE, bytes.len()).ok()?;
        let p = GlobalLock(h) as *mut u8;
        if p.is_null() {
            let _ = GlobalFree(Some(h));
            return None;
        }
        std::ptr::copy_nonoverlapping(bytes.as_ptr(), p, bytes.len());
        let _ = GlobalUnlock(h);
        Some(h.0 as isize)
    }
}

pub fn free(h: isize) {
    unsafe {
        let _ = GlobalFree(Some(HGLOBAL(h as _)));
    }
}

/// The photo as a file (CF_HDROP: paste into Explorer or chat apps), as PNG
/// bytes (apps that keep transparency) and as a bitmap (CF_DIB: everything else).
fn clip(wic: &IWICImagingFactory, path: &Path) -> Option<Vec<(u32, isize)>> {
    const CF_DIB: u32 = 8;
    const CF_HDROP: u32 = 15;
    let mut out = Vec::new();

    // DROPFILES { pFiles, pt, fNC, fWide } + double-NUL-terminated UTF-16 list.
    let mut drop = Vec::new();
    drop.extend_from_slice(&20u32.to_le_bytes());
    drop.extend_from_slice(&[0u8; 12]);
    drop.extend_from_slice(&1u32.to_le_bytes());
    for u in path.as_os_str().to_string_lossy().encode_utf16().chain([0, 0]) {
        drop.extend_from_slice(&u.to_le_bytes());
    }
    out.extend(global(&drop).map(|h| (CF_HDROP, h)));

    let is_png = path.extension().is_some_and(|e| e.eq_ignore_ascii_case("png"));
    if is_png {
        if let Ok(bytes) = std::fs::read(path) {
            let fmt = unsafe { windows::Win32::System::DataExchange::RegisterClipboardFormatW(windows::core::w!("PNG")) };
            out.extend(global(&bytes).map(|h| (fmt, h)));
        }
    }

    // 24-bit bottom-up DIB.
    let dib = (|| unsafe {
        let (frame, w, h) = open(wic, path)?;
        let conv = wic.CreateFormatConverter().ok()?;
        conv.Initialize(&frame, &GUID_WICPixelFormat24bppBGR, WICBitmapDitherTypeNone, None, 0.0, WICBitmapPaletteTypeCustom).ok()?;
        let stride = (w * 3 + 3) & !3;
        let mut px = vec![0u8; (stride * h) as usize];
        conv.CopyPixels(std::ptr::null(), stride, &mut px).ok()?;
        let mut d = Vec::with_capacity(40 + px.len());
        d.extend_from_slice(&40u32.to_le_bytes());
        d.extend_from_slice(&(w as i32).to_le_bytes());
        d.extend_from_slice(&(h as i32).to_le_bytes()); // positive: bottom-up
        d.extend_from_slice(&1u16.to_le_bytes());
        d.extend_from_slice(&24u16.to_le_bytes());
        d.extend_from_slice(&0u32.to_le_bytes()); // BI_RGB
        d.extend_from_slice(&(px.len() as u32).to_le_bytes());
        d.extend_from_slice(&[0u8; 16]);
        for row in px.chunks_exact(stride as usize).rev() {
            d.extend_from_slice(row);
        }
        global(&d)
    })();
    out.extend(dib.map(|h| (CF_DIB, h)));
    (!out.is_empty()).then_some(out)
}
