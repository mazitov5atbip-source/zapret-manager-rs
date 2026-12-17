//! Bulk Crap Uninstaller: поиск, скачивание портативной версии, установка, запуск, удаление.
//! Порт core/bcu.py (zip и 7z распаковываются нативно, без 7z.exe).

use std::fs;
use std::path::{Path, PathBuf};

use crate::net;
use crate::paths;
use crate::updater;
use crate::util;

pub const OWNER: &str = "BCUninstaller";
pub const REPO: &str = "Bulk-Crap-Uninstaller";
pub const RELEASES_URL: &str =
    "https://api.github.com/repos/BCUninstaller/Bulk-Crap-Uninstaller/releases?per_page=20";
pub const USER_AGENT: &str = concat!("ZapretManagerRS/", env!("CARGO_PKG_VERSION"));
const EXE_NAMES: [&str; 2] = ["bcuninstaller.exe", "bulkcrapuninstaller.exe"];

#[derive(Clone, Debug)]
pub struct Release {
    pub tag: String,
    pub asset_name: String,
    pub url: String,
    pub size: u64,
    pub digest: String,
    pub page_url: String,
}

pub fn fallback_release() -> Release {
    Release {
        tag: "v6.2".to_string(),
        asset_name: "BCUninstaller_6.2.0_portable.zip".to_string(),
        url: "https://github.com/BCUninstaller/Bulk-Crap-Uninstaller/releases/download/v6.2/BCUninstaller_6.2.0_portable.zip".to_string(),
        size: 79_654_760,
        digest: "sha256:93f6c3543fdffa02159967decfb887e035b3904a7d9087f3e5d806bbf06c7b78".to_string(),
        page_url: "https://github.com/BCUninstaller/Bulk-Crap-Uninstaller/releases/tag/v6.2".to_string(),
    }
}

pub fn tools_dir() -> PathBuf {
    paths::data_dir().join("tools")
}

pub fn install_dir() -> PathBuf {
    tools_dir().join("BCUninstaller")
}

/// Ищет BCUninstaller.exe в данных приложения (и рядом с exe).
pub fn find_executable() -> Option<PathBuf> {
    let mut bases: Vec<PathBuf> = vec![install_dir(), paths::app_dir().join("tools").join("BCUninstaller")];
    bases.dedup();
    for base in bases {
        if !base.is_dir() {
            continue;
        }
        if let Some(found) = util::find_file_recursive(&base, &EXE_NAMES, 4) {
            return Some(found);
        }
    }
    None
}

pub fn is_installed() -> bool {
    find_executable().is_some()
}

/// Версия из version.txt или имени папки, если известна.
pub fn installed_version() -> String {
    let Some(exe) = find_executable() else {
        return String::new();
    };
    if let Ok(text) = fs::read_to_string(exe.parent().unwrap_or(Path::new("")).join("version.txt")) {
        let marker = text.trim().trim_start_matches('\u{feff}').to_string();
        if !marker.is_empty() {
            return marker;
        }
    }
    for part in exe.iter() {
        let lower = part.to_string_lossy().to_lowercase();
        if lower.contains("bcuninstaller") {
            for token in lower.split(|c: char| !(c.is_ascii_digit() || c == '.')) {
                if token.contains('.') {
                    let t = token.trim_matches('.');
                    if !t.is_empty() {
                        return t.to_string();
                    }
                }
            }
        }
    }
    String::new()
}

/// Последний релиз с портативным архивом (zip или 7z).
pub fn fetch_portable() -> Release {
    let Ok(data) = net::fetch_json(RELEASES_URL, USER_AGENT) else {
        return fallback_release();
    };
    let Some(releases) = data.as_array() else {
        return fallback_release();
    };
    for release in releases {
        let tag = release.get("tag_name").and_then(|v| v.as_str()).unwrap_or("");
        let page_url = release.get("html_url").and_then(|v| v.as_str()).unwrap_or("");
        let Some(assets) = release.get("assets").and_then(|v| v.as_array()) else {
            continue;
        };
        for asset in assets {
            let name = asset.get("name").and_then(|v| v.as_str()).unwrap_or("");
            let lower = name.to_lowercase();
            // Берём только portabl'ный zip: 7z-архивы новых релизов BCU требуют 7z.exe.
            // Если в релизе только 7z — ищем zip в более старом релизе (v6.2).
            if lower.contains("portable") && lower.ends_with(".zip") {
                return Release {
                    tag: tag.to_string(),
                    asset_name: name.to_string(),
                    url: asset.get("browser_download_url").and_then(|v| v.as_str()).unwrap_or("").to_string(),
                    size: asset.get("size").and_then(|v| v.as_u64()).unwrap_or(0),
                    digest: asset.get("digest").and_then(|v| v.as_str()).unwrap_or("").to_string(),
                    page_url: page_url.to_string(),
                };
            }
        }
    }
    fallback_release()
}

/// Скачивает архив BCU и проверяет целостность. Возвращает (размер, sha256).
pub fn download(
    release: &Release,
    destination: &Path,
    progress: &mut dyn FnMut(u64, u64) -> bool,
) -> Result<(u64, String), String> {
    let received = net::download_file(&release.url, destination, USER_AGENT, 900, progress)
        .map_err(|e| format!("Не удалось скачать BCU: {}", e))?;
    if release.asset_name.to_lowercase().ends_with(".zip")
        && !util::file_starts_with(destination, &[0x50, 0x4B])
    {
        return Err("Скачанный файл BCU не является zip".to_string());
    }
    let actual = util::sha256_file(destination)?;
    if !release.digest.is_empty() {
        let expected = release
            .digest
            .to_lowercase()
            .trim_start_matches("sha256:")
            .to_string();
        if actual != expected {
            let _ = fs::remove_file(destination);
            return Err("SHA-256 архива BCU не совпадает с GitHub".to_string());
        }
    }
    Ok((received, actual))
}

/// Скачивает и распаковывает BCU в %LOCALAPPDATA%\ZapretManagerRS\tools\BCUninstaller.
pub fn install(
    release: Option<Release>,
    progress: &mut dyn FnMut(u64, u64) -> bool,
) -> Result<(PathBuf, String, String), String> {
    let release = release.unwrap_or_else(fetch_portable);
    let temp_dir = util::unique_temp_dir("bcu");
    let result = (|| -> Result<(PathBuf, String, String), String> {
        let archive = temp_dir.join(&release.asset_name);
        let (received, hash) = download(&release, &archive, progress)?;
        let unpacked = temp_dir.join("unpacked");
        fs::create_dir_all(&unpacked).map_err(|e| e.to_string())?;
        util::zip_extract(&archive, &unpacked)
            .map_err(|e| format!("Не удалось распаковать BCU: {}", e))?;
        let exe = util::find_file_recursive(&unpacked, &EXE_NAMES, 6)
            .ok_or_else(|| "В архиве BCU не найден BCUninstaller.exe".to_string())?;
        let source = exe.parent().unwrap_or(&unpacked).to_path_buf();

        let target = install_dir();
        let settings_path = target.join("BCUninstaller.settings");
        let settings_data = fs::read(&settings_path).ok();
        if target.exists() {
            util::remove_dir_quiet(&target);
        }
        if let Some(parent) = target.parent() {
            fs::create_dir_all(parent).map_err(|e| e.to_string())?;
        }
        util::copy_dir_all(&source, &target)
            .map_err(|e| format!("Не удалось скопировать BCU: {}", e))?;
        let _ = fs::write(target.join("version.txt"), release.tag.as_bytes());
        if let Some(data) = settings_data {
            let _ = fs::write(&settings_path, data);
        }
        Ok((target, release.tag.clone(), format!("{} байт, SHA-256 {}", received, hash)))
    })();
    util::remove_dir_quiet(&temp_dir);
    result
}

/// Удаляет BCU из данных приложения и рядом с exe.
pub fn remove() -> Vec<PathBuf> {
    crate::winws::kill_processes_by_names(&["BCUninstaller.exe", "bcuninstaller.exe"]);
    let mut removed: Vec<PathBuf> = Vec::new();
    for target in [install_dir(), paths::app_dir().join("tools").join("BCUninstaller")] {
        if !target.is_dir() {
            continue;
        }
        util::remove_dir_quiet(&target);
        if !target.exists() {
            removed.push(target);
        }
    }
    removed
}

/// Проверяет, есть ли более новая портативная версия BCU.
pub fn update_available() -> (bool, String) {
    let current = installed_version();
    let release = fetch_portable();
    if current.is_empty() {
        return (true, release.tag);
    }
    (updater::is_newer(&release.tag, &current), release.tag)
}

/// Запускает BCU; если нужны права администратора (код 740) — через UAC.
pub fn launch() -> Result<(), String> {
    let executable = find_executable().ok_or_else(|| "Bulk Crap Uninstaller не установлен".to_string())?;
    let workdir = executable.parent().unwrap_or(Path::new(".")).to_path_buf();
    match std::process::Command::new(&executable)
        .current_dir(&workdir)
        .spawn()
    {
        Ok(_) => Ok(()),
        Err(err) if err.raw_os_error() == Some(740) => {
            let ok = paths::shell_execute_runas(&executable, &workdir);
            if ok {
                Ok(())
            } else {
                Err("Не удалось запустить BCU (UAC отклонён)".to_string())
            }
        }
        Err(err) => Err(format!("Не удалось запустить BCU: {}", err)),
    }
}
