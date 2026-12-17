//! Discord: поиск установленного клиента, запуск и установка официального установщика.

use std::fs;
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use crate::net;
use crate::probes::USER_AGENT;
use crate::util;

const DOWNLOAD_URL: &str = "https://discord.com/api/download?platform=win";
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

fn base_dir() -> PathBuf {
    PathBuf::from(std::env::var("LOCALAPPDATA").unwrap_or_default()).join("Discord")
}

fn version_key(path: &Path) -> Vec<u64> {
    let name = path
        .parent()
        .and_then(|p| p.file_name())
        .map(|n| n.to_string_lossy().to_lowercase())
        .unwrap_or_default();
    if !name.starts_with("app-") {
        return vec![0];
    }
    let mut parts: Vec<u64> = name[4..]
        .split('.')
        .map(|c| c.parse::<u64>().unwrap_or(0))
        .collect();
    if parts.is_empty() {
        parts.push(0);
    }
    parts
}

/// Ищет Discord (Squirrel: %LOCALAPPDATA%\Discord\app-*\Discord.exe).
pub fn find_executable() -> Option<PathBuf> {
    let base = base_dir();
    if !base.is_dir() {
        return None;
    }
    let mut candidates: Vec<PathBuf> = Vec::new();
    if let Ok(rd) = fs::read_dir(&base) {
        for entry in rd.flatten() {
            let name = entry.file_name().to_string_lossy().to_lowercase();
            if name.starts_with("app-") {
                let exe = entry.path().join("Discord.exe");
                if exe.is_file() {
                    candidates.push(exe);
                }
            }
        }
    }
    if !candidates.is_empty() {
        candidates.sort_by(|a, b| version_key(a).cmp(&version_key(b)));
        return candidates.pop();
    }
    let launcher = base.join("Discord.exe");
    if launcher.is_file() {
        return Some(launcher);
    }
    None
}

pub fn is_installed() -> bool {
    find_executable().is_some()
}

pub fn installed_version() -> String {
    let Some(exe) = find_executable() else {
        return String::new();
    };
    let Some(parent) = exe.parent() else {
        return String::new();
    };
    let name = parent
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_default();
    if let Some(rest) = name.strip_prefix("app-").or_else(|| name.strip_prefix("APP-")) {
        return rest.to_string();
    }
    String::new()
}

/// Запускает Discord (через Update.exe, если он есть).
pub fn launch() -> Result<(), String> {
    let exe = find_executable().ok_or_else(|| "Discord не установлен".to_string())?;
    let base = base_dir();
    let update = base.join("Update.exe");
    if update.is_file() {
        Command::new(&update)
            .args(["--processStart", "Discord.exe"])
            .current_dir(&base)
            .spawn()
            .map(|_| ())
            .map_err(|e| format!("Не удалось запустить Discord: {}", e))
    } else {
        Command::new(&exe)
            .current_dir(exe.parent().unwrap_or(Path::new(".")))
            .spawn()
            .map(|_| ())
            .map_err(|e| format!("Не удалось запустить Discord: {}", e))
    }
}

fn wait_installer(program: &Path, args: &[&str], hide: bool, timeout_secs: u64) -> Option<i32> {
    let mut cmd = Command::new(program);
    cmd.args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    if hide {
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    let mut child = cmd.spawn().ok()?;
    let started = Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return Some(status.code().unwrap_or(-1)),
            Ok(None) => {
                if started.elapsed() > Duration::from_secs(timeout_secs) {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Some(-1);
                }
                std::thread::sleep(Duration::from_millis(150));
            }
            Err(_) => return None,
        }
    }
}

/// Скачивает и запускает официальный установщик Discord.
pub fn install(
    progress: &mut dyn FnMut(u64, u64) -> bool,
    cancel: &dyn Fn() -> bool,
) -> Result<PathBuf, String> {
    let temp_dir = util::unique_temp_dir("discord");
    let setup = temp_dir.join("DiscordSetup.exe");
    let result = (|| -> Result<PathBuf, String> {
        let size = net::download_file(DOWNLOAD_URL, &setup, USER_AGENT, 900, progress)
            .map_err(|e| format!("Не удалось скачать Discord: {}", e))?;
        if size < 1_000_000 {
            return Err("Установщик Discord скачался не полностью".to_string());
        }
        let code = wait_installer(&setup, &["--silent"], true, 600);
        if code != Some(0) {
            // Тихая установка не сработала — запускаем обычный установщик.
            wait_installer(&setup, &[], false, 600);
        }
        let deadline = Instant::now() + Duration::from_secs(90);
        while Instant::now() < deadline {
            if cancel() {
                return Err("Установка отменена".to_string());
            }
            if let Some(exe) = find_executable() {
                return Ok(exe);
            }
            std::thread::sleep(Duration::from_secs(1));
        }
        Err("Установщик завершился, но Discord.exe не найден".to_string())
    })();
    util::remove_dir_quiet(&temp_dir);
    result
}
