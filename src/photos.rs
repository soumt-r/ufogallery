//! The photo folder: where it is, the photos in it, and a watcher thread that
//! reports new ones. The watcher blocks in ReadDirectoryChangesW (recursive),
//! so it costs nothing while no photo is taken.

use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

use windows::core::{HSTRING, PCWSTR};
use windows::Win32::Foundation::{CloseHandle, HWND, LPARAM, WAIT_OBJECT_0, WPARAM};
use windows::Win32::Storage::FileSystem::*;
use windows::Win32::System::IO::{GetOverlappedResult, OVERLAPPED};
use windows::Win32::System::Threading::{CreateEventW, WaitForSingleObject, INFINITE};
use windows::Win32::UI::WindowsAndMessaging::PostMessageW;

pub const WM_PHOTOS: u32 = 0x8000 + 1; // WM_APP + 1

#[derive(Clone)]
pub struct Photo {
    pub path: PathBuf,
    /// Last write time, ms since 1970. Newest first in the list.
    pub time: u64,
}

pub enum Event {
    /// The whole folder, newest first (start, or after a buffer overflow).
    All(Vec<Photo>),
    Added(Photo),
    Removed(PathBuf),
    /// The folder doesn't exist (yet); we wait for it.
    Missing,
}

static EVENTS: Mutex<Vec<Event>> = Mutex::new(Vec::new());

pub fn take_events() -> Vec<Event> {
    std::mem::take(&mut *EVENTS.lock().unwrap())
}

fn send(hwnd: isize, e: Event) {
    EVENTS.lock().unwrap().push(e);
    unsafe {
        let _ = PostMessageW(Some(HWND(hwnd as _)), WM_PHOTOS, WPARAM(0), LPARAM(0));
    }
}

pub fn is_photo(p: &Path) -> bool {
    let ext = p.extension().and_then(|e| e.to_str()).unwrap_or("").to_ascii_lowercase();
    matches!(ext.as_str(), "png" | "jpg" | "jpeg" | "webp")
}

fn mtime(m: &std::fs::Metadata) -> u64 {
    m.modified().ok().and_then(|t| t.duration_since(UNIX_EPOCH).ok()).map(|d| d.as_millis() as u64).unwrap_or(0)
}

pub fn now_ms() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(0)
}

/// VRChat's own setting (picture_output_folder in its config.json), else
/// Pictures\VRChat.
pub fn default_folder() -> PathBuf {
    if let Ok(home) = std::env::var("USERPROFILE") {
        let cfg = Path::new(&home).join(r"AppData\LocalLow\VRChat\VRChat\config.json");
        if let Some(f) = std::fs::read_to_string(cfg).ok().and_then(|t| json_string(&t, "picture_output_folder")) {
            if !f.trim().is_empty() {
                return PathBuf::from(f);
            }
        }
    }
    pictures().join("VRChat")
}

fn pictures() -> PathBuf {
    use windows::Win32::UI::Shell::{FOLDERID_Pictures, SHGetKnownFolderPath, KF_FLAG_DEFAULT};
    unsafe {
        if let Ok(p) = SHGetKnownFolderPath(&FOLDERID_Pictures, KF_FLAG_DEFAULT, None) {
            let s = p.to_string().unwrap_or_default();
            windows::Win32::System::Com::CoTaskMemFree(Some(p.0 as _));
            if !s.is_empty() {
                return PathBuf::from(s);
            }
        }
    }
    PathBuf::from(std::env::var("USERPROFILE").unwrap_or_default()).join("Pictures")
}

/// The string value of `"key": "..."` in a JSON text (enough for one flat key).
fn json_string(text: &str, key: &str) -> Option<String> {
    let at = text.find(&format!("\"{key}\""))?;
    let rest = &text[at + key.len() + 2..];
    let rest = rest.trim_start().strip_prefix(':')?.trim_start().strip_prefix('"')?;
    let mut out = String::new();
    let mut chars = rest.chars();
    while let Some(c) = chars.next() {
        match c {
            '"' => return Some(out),
            '\\' => match chars.next()? {
                'n' => out.push('\n'),
                't' => out.push('\t'),
                'u' => {
                    let h: String = chars.by_ref().take(4).collect();
                    out.push(char::from_u32(u32::from_str_radix(&h, 16).ok()?)?);
                }
                c => out.push(c),
            },
            c => out.push(c),
        }
    }
    None
}

/// Subfolders to leave out (`ignore` in the settings).
pub struct Filter {
    root: PathBuf,
    /// Each rule as lowercase path parts: one part = that folder name anywhere,
    /// more = that path from the photo folder.
    rules: Vec<Vec<String>>,
}

fn parts(p: &Path) -> Vec<String> {
    p.components().filter_map(|c| c.as_os_str().to_str()).map(|s| s.to_lowercase()).collect()
}

impl Filter {
    pub fn new(root: &Path, ignore: &[String]) -> Filter {
        let rules = ignore
            .iter()
            .map(|r| parts(Path::new(r.trim().trim_matches(['\\', '/']))))
            .filter(|r| !r.is_empty())
            .collect();
        Filter { root: root.to_path_buf(), rules }
    }

    /// Whether `path` (a folder, or a file in one) is in an ignored folder.
    pub fn skips(&self, path: &Path) -> bool {
        let Ok(rel) = path.strip_prefix(&self.root) else { return false };
        let rel = parts(rel);
        self.rules.iter().any(|r| if r.len() == 1 { rel.contains(&r[0]) } else { rel.starts_with(r) })
    }
}

/// Every photo under `dir`, newest first.
pub fn scan(dir: &Path, f: &Filter) -> Vec<Photo> {
    let mut v = Vec::new();
    if !f.skips(dir) {
        scan_into(dir, f, &mut v);
    }
    v.sort_by(|a, b| b.time.cmp(&a.time).then_with(|| b.path.cmp(&a.path)));
    v
}

fn scan_into(dir: &Path, f: &Filter, v: &mut Vec<Photo>) {
    let Ok(rd) = std::fs::read_dir(dir) else { return };
    for e in rd.flatten() {
        let Ok(m) = e.metadata() else { continue };
        let p = e.path();
        if m.is_dir() {
            if !f.skips(&p) {
                scan_into(&p, f, v);
            }
        } else if is_photo(&p) {
            v.push(Photo { time: mtime(&m), path: p });
        }
    }
}

pub fn start(root: PathBuf, ignore: Vec<String>, hwnd: HWND) {
    let hwnd = hwnd.0 as isize;
    let filter = Filter::new(&root, &ignore);
    std::thread::spawn(move || {
        unsafe {
            use windows::Win32::System::Threading::*;
            let _ = SetThreadPriority(GetCurrentThread(), THREAD_MODE_BACKGROUND_BEGIN);
        }
        loop {
            if root.is_dir() {
                watch(&root, &filter, hwnd);
            } else {
                send(hwnd, Event::Missing);
                wait_for(&root);
            }
        }
    });
}

/// Block until `root` might exist: watch its nearest existing ancestor.
fn wait_for(root: &Path) {
    let mut anc = root.parent();
    while let Some(a) = anc {
        if a.is_dir() {
            break;
        }
        anc = a.parent();
    }
    let Some(a) = anc else {
        std::thread::sleep(std::time::Duration::from_secs(30));
        return;
    };
    unsafe {
        let Ok(h) = FindFirstChangeNotificationW(&HSTRING::from(a.as_os_str()), false, FILE_NOTIFY_CHANGE_DIR_NAME) else {
            std::thread::sleep(std::time::Duration::from_secs(30));
            return;
        };
        // Recheck now: it may have appeared between the test and the watch.
        if !root.is_dir() && WaitForSingleObject(h, INFINITE) == WAIT_OBJECT_0 {
            std::thread::sleep(std::time::Duration::from_millis(200));
        }
        let _ = FindCloseChangeNotification(h);
    }
}

/// Scan, then report changes until the folder goes away.
fn watch(root: &Path, f: &Filter, hwnd: isize) {
    unsafe {
        let Ok(dir) = CreateFileW(
            &HSTRING::from(root.as_os_str()),
            FILE_LIST_DIRECTORY.0,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            None,
            OPEN_EXISTING,
            FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OVERLAPPED,
            None,
        ) else {
            std::thread::sleep(std::time::Duration::from_secs(5));
            return;
        };
        let Ok(ev) = CreateEventW(None, true, false, PCWSTR::null()) else {
            let _ = CloseHandle(dir);
            return;
        };
        let mut buf = vec![0u32; 16 * 1024]; // 64 KB, DWORD aligned
        let filter = FILE_NOTIFY_CHANGE_FILE_NAME | FILE_NOTIFY_CHANGE_DIR_NAME;
        let mut first = true;
        loop {
            let mut ov = OVERLAPPED { hEvent: ev, ..Default::default() };
            let ok = ReadDirectoryChangesW(dir, buf.as_mut_ptr() as _, (buf.len() * 4) as u32, true, filter, None, Some(&mut ov), None);
            if ok.is_err() {
                break;
            }
            // Listening already, so nothing taken during the scan is missed.
            if first {
                send(hwnd, Event::All(scan(root, f)));
                first = false;
            }
            let mut got = 0u32;
            if GetOverlappedResult(dir, &ov, &mut got, true).is_err() {
                break; // folder deleted or renamed
            }
            if got == 0 {
                // Too many changes for the buffer: start over.
                send(hwnd, Event::All(scan(root, f)));
                continue;
            }
            let bytes = std::slice::from_raw_parts(buf.as_ptr() as *const u8, got as usize);
            let mut off = 0usize;
            loop {
                let next = u32::from_le_bytes(bytes[off..off + 4].try_into().unwrap()) as usize;
                let action = u32::from_le_bytes(bytes[off + 4..off + 8].try_into().unwrap());
                let len = u32::from_le_bytes(bytes[off + 8..off + 12].try_into().unwrap()) as usize;
                let name: Vec<u16> = bytes[off + 12..off + 12 + len].chunks_exact(2).map(|c| u16::from_le_bytes([c[0], c[1]])).collect();
                let path = root.join(String::from_utf16_lossy(&name));
                if !f.skips(&path) {
                    changed(hwnd, f, action, path);
                }
                if next == 0 {
                    break;
                }
                off += next;
            }
        }
        let _ = CloseHandle(ev);
        let _ = CloseHandle(dir);
    }
}

fn changed(hwnd: isize, f: &Filter, action: u32, path: PathBuf) {
    match FILE_ACTION(action) {
        FILE_ACTION_ADDED | FILE_ACTION_RENAMED_NEW_NAME => match std::fs::metadata(&path) {
            Ok(m) if m.is_dir() => {
                // A folder moved in: its photos, oldest first so the newest ends on top.
                for p in scan(&path, f).into_iter().rev() {
                    send(hwnd, Event::Added(p));
                }
            }
            Ok(m) if is_photo(&path) => send(hwnd, Event::Added(Photo { time: mtime(&m).max(1), path })),
            // Still being created and not visible yet: it's new, so now.
            Err(_) if is_photo(&path) => send(hwnd, Event::Added(Photo { time: now_ms(), path })),
            _ => {}
        },
        FILE_ACTION_REMOVED | FILE_ACTION_RENAMED_OLD_NAME => send(hwnd, Event::Removed(path)),
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ignore_rules() {
        let root = Path::new(r"C:\Pics\VRChat");
        let f = Filter::new(root, &["Framed".into(), "2024-01\\".into(), "/a/b".into()]);
        assert!(f.skips(Path::new(r"C:\Pics\VRChat\Framed")));
        assert!(f.skips(Path::new(r"C:\Pics\VRChat\framed\x.png")));
        assert!(f.skips(Path::new(r"C:\Pics\VRChat\2026-12\Framed\x.png")));
        assert!(f.skips(Path::new(r"C:\Pics\VRChat\2024-01\VRChat_1.png")));
        assert!(!f.skips(Path::new(r"C:\Pics\VRChat\2026-12\2024-01x.png")));
        assert!(f.skips(Path::new(r"C:\Pics\VRChat\a\b\c.png")));
        assert!(!f.skips(Path::new(r"C:\Pics\VRChat\b\a\c.png")));
        assert!(!f.skips(Path::new(r"C:\Pics\VRChat\2026-12\VRChat_1.png")));
        // The root itself is never skipped, even if its name matches.
        let f = Filter::new(Path::new(r"C:\Framed"), &["Framed".into()]);
        assert!(!f.skips(Path::new(r"C:\Framed\x.png")));
    }
}
