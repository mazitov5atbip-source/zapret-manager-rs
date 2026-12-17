//! Пути приложения, права администратора и авто-поиск папки zapret.

use std::ffi::OsStr;
use std::os::windows::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use windows_sys::Win32::Foundation::{CloseHandle, GetLastError, ERROR_ALREADY_EXISTS, HANDLE};
use windows_sys::Win32::System::Threading::CreateMutexW;
use windows_sys::Win32::UI::Shell::{IsUserAnAdmin, ShellExecuteW};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    MessageBoxW, MB_ICONERROR, MB_ICONINFORMATION, MB_OK, SW_SHOWNORMAL,
};

pub const APP_NAME: &str = "ZapretManagerRS";
pub const APP_TITLE: &str = "Zapret Manager RS";
pub const APP_VERSION: &str = env!("CARGO_PKG_VERSION");
const MUTEX_NAME: &str = "ZapretManagerRS_SingleInstance_v1";
const PORTABLE_FLAGS: [&str; 3] = ["portable.flag", ".portable", "portable.txt"];

pub fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

fn wide_os(s: &OsStr) -> Vec<u16> {
    s.encode_wide().chain(std::iter::once(0)).collect()
}

pub fn app_dir() -> PathBuf {
    std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|p| p.to_path_buf()))
        .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")))
}

fn writable(path: &Path) -> bool {
    if std::fs::create_dir_all(path).is_err() {
        return false;
    }
    let probe = path.join(format!(".write-test-{}", std::process::id()));
    match std::fs::write(&probe, b"ok") {
        Ok(()) => {
            let _ = std::fs::remove_file(&probe);
            true
        }
        Err(_) => false,
    }
}

/// Папка для config.json и логов: `%LOCALAPPDATA%\ZapretManagerRS`,
/// либо папка рядом с exe, если рядом лежит portable.flag.
pub fn data_dir() -> PathBuf {
    let base = app_dir();
    if PORTABLE_FLAGS.iter().any(|f| base.join(f).is_file()) && writable(&base) {
        return base;
    }
    let env = std::env::var("LOCALAPPDATA")
        .ok()
        .filter(|s| !s.is_empty())
        .or_else(|| std::env::var("APPDATA").ok().filter(|s| !s.is_empty()))
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."));
    let dir = env.join(APP_NAME);
    let _ = std::fs::create_dir_all(&dir);
    dir
}

pub fn logs_dir() -> PathBuf {
    let dir = data_dir().join("logs");
    let _ = std::fs::create_dir_all(&dir);
    dir
}

pub fn backups_dir() -> PathBuf {
    data_dir().join("backup")
}

pub fn exports_dir() -> PathBuf {
    let dir = data_dir().join("exports");
    let _ = std::fs::create_dir_all(&dir);
    dir
}

pub fn is_admin() -> bool {
    unsafe { IsUserAnAdmin() != 0 }
}

pub fn message_box(text: &str, error: bool) {
    let t = wide(text);
    let c = wide(APP_TITLE);
    let icon = if error { MB_ICONERROR } else { MB_ICONINFORMATION };
    unsafe {
        MessageBoxW(
            std::ptr::null_mut(),
            t.as_ptr(),
            c.as_ptr(),
            MB_OK | icon,
        );
    }
}

fn quote_arg(a: &str) -> String {
    if a.contains(' ') || a.contains('"') {
        format!("\"{}\"", a.replace('"', "\\\""))
    } else {
        a.to_string()
    }
}

/// Перезапускает себя с правами администратора (UAC). true — запрос отправлен.
pub fn relaunch_as_admin() -> bool {
    let Ok(exe) = std::env::current_exe() else {
        return false;
    };
    let args: Vec<String> = std::env::args().skip(1).collect();
    let params = args
        .iter()
        .map(|a| quote_arg(a))
        .collect::<Vec<_>>()
        .join(" ");
    let verb = wide("runas");
    let file = wide_os(exe.as_os_str());
    let params_w = wide(&params);
    let dir_w = wide_os(app_dir().as_os_str());
    let h = unsafe {
        ShellExecuteW(
            std::ptr::null_mut(),
            verb.as_ptr(),
            file.as_ptr(),
            if params.is_empty() {
                std::ptr::null()
            } else {
                params_w.as_ptr()
            },
            dir_w.as_ptr(),
            SW_SHOWNORMAL,
        )
    };
    (h as isize) > 32
}

/// Запускает произвольный exe с повышенными правами (UAC). true — запрос отправлен.
pub fn shell_execute_runas(exe: &Path, workdir: &Path) -> bool {
    let verb = wide("runas");
    let file = wide_os(exe.as_os_str());
    let dir_w = wide_os(workdir.as_os_str());
    let h = unsafe {
        ShellExecuteW(
            std::ptr::null_mut(),
            verb.as_ptr(),
            file.as_ptr(),
            std::ptr::null(),
            dir_w.as_ptr(),
            SW_SHOWNORMAL,
        )
    };
    (h as isize) > 32
}

pub fn open_folder(path: &Path) {
    let verb = wide("open");
    let file = wide_os(path.as_os_str());
    unsafe {
        ShellExecuteW(
            std::ptr::null_mut(),
            verb.as_ptr(),
            file.as_ptr(),
            std::ptr::null(),
            std::ptr::null(),
            SW_SHOWNORMAL,
        );
    }
}

/// Именованный мьютекс, чтобы не запускать два экземпляра.
pub struct SingleInstance {
    handle: HANDLE,
}

impl SingleInstance {
    pub fn acquire() -> Option<Self> {
        let name = wide(MUTEX_NAME);
        let handle = unsafe { CreateMutexW(std::ptr::null(), 0, name.as_ptr()) };
        if handle.is_null() {
            return Some(Self { handle });
        }
        if unsafe { GetLastError() } == ERROR_ALREADY_EXISTS {
            unsafe { CloseHandle(handle) };
            return None;
        }
        Some(Self { handle })
    }
}

impl Drop for SingleInstance {
    fn drop(&mut self) {
        if !self.handle.is_null() {
            unsafe { CloseHandle(self.handle) };
        }
    }
}

// --------------------------------------------------------------------- zapret

pub fn is_zapret_root(path: &Path) -> bool {
    let has_ws = path.join("bin").join("winws.exe").is_file()
        || path.join("bin").join("winws2.exe").is_file();
    if !has_ws {
        return false;
    }
    let Ok(rd) = std::fs::read_dir(path) else {
        return false;
    };
    for entry in rd.flatten() {
        let name = entry.file_name().to_string_lossy().to_lowercase();
        if name.starts_with("general") && name.ends_with(".bat") {
            return true;
        }
    }
    false
}

fn exe_mtime(path: &Path) -> SystemTime {
    for name in ["winws.exe", "winws2.exe"] {
        if let Ok(m) = std::fs::metadata(path.join("bin").join(name)).and_then(|m| m.modified()) {
            return m;
        }
    }
    SystemTime::UNIX_EPOCH
}

/// Если выбрана родительская папка — ищет внутри подпапку с zapret.
pub fn resolve_root(path: &Path) -> Option<PathBuf> {
    if path.as_os_str().is_empty() || !path.exists() {
        return None;
    }
    if is_zapret_root(path) {
        return Some(path.to_path_buf());
    }
    let mut candidates: Vec<PathBuf> = Vec::new();
    if let Ok(rd) = std::fs::read_dir(path) {
        for entry in rd.flatten() {
            let p = entry.path();
            if p.is_dir() && is_zapret_root(&p) {
                candidates.push(p);
            }
        }
    }
    candidates.sort_by(|a, b| exe_mtime(b).cmp(&exe_mtime(a)));
    candidates.into_iter().next()
}

fn search_bases() -> Vec<PathBuf> {
    let mut bases: Vec<PathBuf> = Vec::new();
    let app = app_dir();
    bases.push(app.clone());
    if let Some(parent) = app.parent() {
        bases.push(parent.to_path_buf());
    }
    if let Ok(cwd) = std::env::current_dir() {
        bases.push(cwd);
    }
    let home = std::env::var("USERPROFILE")
        .ok()
        .filter(|s| !s.is_empty())
        .map(PathBuf::from);
    if let Some(home) = &home {
        bases.push(home.join("Desktop"));
        bases.push(home.join("Downloads"));
        bases.push(home.join("Documents"));
    }
    if let Ok(od) = std::env::var("OneDrive") {
        if !od.is_empty() {
            bases.push(PathBuf::from(od).join("Desktop"));
        }
    }
    bases
}

/// Ищет папку zapret: ZAPRET_ROOT, сохранённый путь, затем типичные места.
pub fn find_zapret_root(configured: Option<&str>) -> Option<PathBuf> {
    let env_root = std::env::var("ZAPRET_ROOT").ok().filter(|s| !s.trim().is_empty());
    let mut found: Vec<PathBuf> = Vec::new();

    let try_path = |raw: &Path, found: &mut Vec<PathBuf>| -> Option<PathBuf> {
        let resolved = resolve_root(raw)?;
        let key = resolved.display().to_string().to_lowercase();
        if !found.iter().any(|p| p.display().to_string().to_lowercase() == key) {
            found.push(resolved.clone());
        }
        Some(resolved)
    };

    for raw in [env_root.as_deref(), configured] {
        if let Some(raw) = raw {
            if !raw.trim().is_empty() {
                if let Some(p) = try_path(Path::new(raw.trim()), &mut found) {
                    return Some(p);
                }
            }
        }
    }

    for base in search_bases() {
        if base.as_os_str().is_empty() {
            continue;
        }
        if try_path(&base, &mut found).is_some() {
            continue;
        }
        if let Ok(rd) = std::fs::read_dir(&base) {
            let mut children: Vec<PathBuf> = rd
                .flatten()
                .map(|e| e.path())
                .filter(|p| p.is_dir())
                .collect();
            children.sort();
            for child in children {
                if try_path(&child, &mut found).is_some() {
                    break;
                }
            }
        }
    }

    found.into_iter().max_by_key(|p| {
        let name_score = if p
            .file_name()
            .map(|n| n.to_string_lossy().to_lowercase().contains("zapret"))
            .unwrap_or(false)
        {
            2
        } else {
            0
        };
        (name_score, exe_mtime(p))
    })
}
