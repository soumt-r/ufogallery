//! UFO Gallery: a VRChat photo gallery that lives in VR as a UFOverlay add-on: the photo
//! you just took shows up large at once, like the screen at a photo studio.
//!
//!   UfoGallery.exe                  the add-on (an off-screen window)
//!   UfoGallery.exe --onscreen       on the desktop, to try without a headset
//!   UfoGallery.exe --folder <path>  watch this folder instead
//!   UfoGallery.exe --no-ask         start off-screen without asking (scripts)
//!
//! The name comes from the `[[bin]]` name in Cargo.toml (see `NAME`).

#![windows_subsystem = "windows"]

mod decode;
mod gfx;
mod photos;
mod ui;

use std::path::PathBuf;

use windows::core::HSTRING;
use windows::Win32::Foundation::{GetLastError, ERROR_ALREADY_EXISTS};
use windows::Win32::System::Com::{CoInitializeEx, COINIT_APARTMENTTHREADED, COINIT_DISABLE_OLE1DDE};
use windows::Win32::System::Threading::CreateMutexW;

/// The exe's name: window class `UFOverlay.Addon.<NAME>`, ini, mutex.
pub const NAME: &str = env!("CARGO_BIN_NAME");
/// What people see: window title and dialogs.
pub const TITLE: &str = "UFO Gallery";

/// Settings read once at start from `<NAME>.ini` next to the exe.
pub struct Settings {
    pub folder: PathBuf,
    pub scale: f32,
}

const INI_TEMPLATE: &str = "\
; Photo folder to watch, with its subfolders.
; Empty: the folder set in VRChat, else Pictures\\VRChat.
folder =
; Panel size (1 = 1200 x 869 px).
scale = 1
";

fn exe_dir() -> PathBuf {
    std::env::current_exe().ok().and_then(|p| p.parent().map(|d| d.to_path_buf())).unwrap_or_default()
}

fn read_settings(args: &[String]) -> Settings {
    let ini = exe_dir().join(format!("{NAME}.ini"));
    let text = std::fs::read_to_string(&ini).unwrap_or_else(|_| {
        let _ = std::fs::write(&ini, INI_TEMPLATE.replace('\n', "\r\n"));
        String::new()
    });
    let mut folder = String::new();
    let mut scale = 1.0f32;
    for line in text.lines() {
        let line = line.trim();
        if line.starts_with(';') || line.starts_with('#') {
            continue;
        }
        let Some((k, v)) = line.split_once('=') else { continue };
        let v = v.trim().trim_matches('"');
        match k.trim().to_ascii_lowercase().as_str() {
            "folder" => folder = v.to_string(),
            "scale" => scale = v.parse().unwrap_or(1.0),
            _ => {}
        }
    }
    if let Some(i) = args.iter().position(|a| a == "--folder") {
        if let Some(f) = args.get(i + 1) {
            folder = f.clone();
        }
    }
    let folder = if folder.is_empty() { photos::default_folder() } else { PathBuf::from(expand_env(&folder)) };
    Settings { folder, scale: scale.clamp(0.4, 3.0) }
}

/// `%USERPROFILE%\Pictures` style variables.
fn expand_env(s: &str) -> String {
    let mut out = String::new();
    let mut rest = s;
    while let Some(a) = rest.find('%') {
        let Some(b) = rest[a + 1..].find('%') else { break };
        out.push_str(&rest[..a]);
        let var = &rest[a + 1..a + 1 + b];
        out.push_str(&std::env::var(var).unwrap_or_else(|_| format!("%{var}%")));
        rest = &rest[a + 2 + b..];
    }
    out.push_str(rest);
    out
}

/// Korean if Windows is in Korean, else English.
pub fn korean() -> bool {
    use windows::Win32::Globalization::GetUserDefaultUILanguage;
    (unsafe { GetUserDefaultUILanguage() } & 0x3ff) == 0x12
}

pub fn tr(ko: &'static str, en: &'static str) -> &'static str {
    static KO: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    if *KO.get_or_init(korean) {
        ko
    } else {
        en
    }
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let has = |a: &str| args.iter().any(|x| x == a);
    unsafe {
        let _ = windows::Win32::UI::HiDpi::SetProcessDpiAwarenessContext(windows::Win32::UI::HiDpi::DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE);
    }
    // One per copy of the exe (UFOverlay may start it while one already runs).
    let exe = std::env::current_exe().map(|p| p.to_string_lossy().to_lowercase()).unwrap_or_default();
    let id = exe.bytes().fold(0x811c_9dc5u32, |h, b| (h ^ b as u32).wrapping_mul(0x0100_0193));
    let _guard = unsafe { CreateMutexW(None, false, &HSTRING::from(format!("Local\\{NAME}.Addon.{id:08x}"))) };
    if unsafe { GetLastError() } == ERROR_ALREADY_EXISTS {
        return;
    }
    let onscreen = has("--onscreen");
    if !onscreen && !has("--no-ask") && !started_by_ufoverlay() && !confirm_manual_start() {
        return;
    }
    let s = read_settings(&args);
    ui::run(s, onscreen);
}

/// Whether our parent process is UFOverlay (which starts enabled add-ons).
fn started_by_ufoverlay() -> bool {
    use windows::Win32::System::Diagnostics::ToolHelp::*;
    use windows::Win32::System::Threading::GetCurrentProcessId;
    unsafe {
        let Ok(snap) = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) else { return false };
        let mut procs = Vec::new();
        let mut e = PROCESSENTRY32W { dwSize: std::mem::size_of::<PROCESSENTRY32W>() as u32, ..Default::default() };
        if Process32FirstW(snap, &mut e).is_ok() {
            loop {
                let n = e.szExeFile.iter().position(|&c| c == 0).unwrap_or(e.szExeFile.len());
                procs.push((e.th32ProcessID, e.th32ParentProcessID, String::from_utf16_lossy(&e.szExeFile[..n]).to_lowercase()));
                if Process32NextW(snap, &mut e).is_err() {
                    break;
                }
            }
        }
        let _ = windows::Win32::Foundation::CloseHandle(snap);
        let me = GetCurrentProcessId();
        let parent = procs.iter().find(|p| p.0 == me).map(|p| p.1);
        parent.and_then(|pp| procs.iter().find(|p| p.0 == pp)).is_some_and(|p| p.2.starts_with("ufoverlay"))
    }
}

/// Started by double-click: it would sit off-screen, so ask first.
fn confirm_manual_start() -> bool {
    use windows::Win32::UI::WindowsAndMessaging::*;
    let text = HSTRING::from(tr(
        "UFOverlay 애드온입니다. UFOverlay 설정 → 애드온에서 켜면 VR 안에 패널로 나타나요.\n\n화면 밖에서 그냥 실행할까요?",
        "This is a UFOverlay add-on. Turn it on in UFOverlay Settings → Add-ons and it shows up as a panel in VR.\n\nRun it off-screen anyway?",
    ));
    let r = unsafe { MessageBoxW(None, &text, &HSTRING::from(TITLE), MB_YESNO | MB_ICONQUESTION | MB_DEFBUTTON2 | MB_SETFOREGROUND) };
    r == IDYES
}
