//! Обновление zapret-discord-youtube с GitHub: проверка, скачивание, установка с бэкапом и откатом.
//! Порт core/updater.py.

use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::{Duration, SystemTime};

use regex::Regex;

use crate::net;
use crate::util;

pub const OWNER: &str = "Flowseal";
pub const REPO: &str = "zapret-discord-youtube";
pub const UA: &str = concat!("ZapretManagerRS/", env!("CARGO_PKG_VERSION"));
const USER_FILES: [&str; 3] = [
    "list-general-user.txt",
    "list-exclude-user.txt",
    "ipset-exclude-user.txt",
];

#[derive(Clone, Debug)]
pub struct ReleaseInfo {
    pub tag: String,
    pub page_url: String,
    pub zip_url: String,
    pub size: u64,
    pub digest: String,
}

fn re_version() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(\d+(?:\.\d+)*)").unwrap())
}

pub fn parse_version(value: &str) -> Vec<u64> {
    match re_version().captures(value) {
        Some(caps) => caps[1]
            .split('.')
            .filter_map(|p| p.parse::<u64>().ok())
            .collect(),
        None => Vec::new(),
    }
}

/// True, если на GitHub версия новее установленной (или локальная неизвестна).
pub fn is_newer(remote: &str, local: &str) -> bool {
    let remote_parts = parse_version(remote);
    if remote_parts.is_empty() {
        return false;
    }
    if local.is_empty() {
        return true;
    }
    let local_parts = parse_version(local);
    if local_parts.is_empty() {
        return true;
    }
    let width = remote_parts.len().max(local_parts.len());
    for i in 0..width {
        let a = *remote_parts.get(i).unwrap_or(&0);
        let b = *local_parts.get(i).unwrap_or(&0);
        if a != b {
            return a > b;
        }
    }
    false
}

/// Пытается понять установленную версию по имени папки zapret-...-1.10.4.
pub fn detect_local_version(root: &Path) -> String {
    let name = root
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_default();
    let Ok(re) = Regex::new(r"(\d+\.\d+(?:\.\d+)*)$") else {
        return String::new();
    };
    re.captures(&name)
        .map(|c| c[1].to_string())
        .unwrap_or_default()
}

fn tag_from_redirect() -> Result<String, String> {
    let url = format!(
        "https://github.com/{}/{}/releases/latest",
        OWNER, REPO
    );
    let (_status, effective) = net::resolve_effective_url(&url, UA, 15)?;
    if let Some(pos) = effective.find("/releases/tag/") {
        let rest = &effective[pos + "/releases/tag/".len()..];
        let tag = rest.split(['/', '?', '#']).next().unwrap_or("");
        if !tag.is_empty() {
            return Ok(tag.to_string());
        }
    }
    Err("Не удалось определить последнюю версию на GitHub".to_string())
}

fn codeload_url(tag: &str) -> String {
    format!(
        "https://codeload.github.com/{}/{}/zip/refs/tags/{}",
        OWNER, REPO, tag
    )
}

pub fn fetch_latest() -> Result<ReleaseInfo, String> {
    let api = format!(
        "https://api.github.com/repos/{}/{}/releases/latest",
        OWNER, REPO
    );
    match net::fetch_json(&api, UA) {
        Ok(data) => {
            let tag = data
                .get("tag_name")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .trim()
                .to_string();
            if tag.is_empty() {
                return Err("В ответе GitHub нет tag_name".to_string());
            }
            let mut zip_url = codeload_url(&tag);
            let mut size = 0u64;
            let mut digest = String::new();
            if let Some(assets) = data.get("assets").and_then(|v| v.as_array()) {
                for asset in assets {
                    let name = asset
                        .get("name")
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .to_lowercase();
                    if name.ends_with(".zip") && name.contains("zapret") {
                        zip_url = asset
                            .get("browser_download_url")
                            .and_then(|v| v.as_str())
                            .unwrap_or(&zip_url)
                            .to_string();
                        size = asset.get("size").and_then(|v| v.as_u64()).unwrap_or(0);
                        digest = asset
                            .get("digest")
                            .and_then(|v| v.as_str())
                            .unwrap_or("")
                            .to_string();
                        break;
                    }
                }
            }
            let page_url = data
                .get("html_url")
                .and_then(|v| v.as_str())
                .map(|s| s.to_string())
                .unwrap_or_else(|| {
                    format!(
                        "https://github.com/{}/{}/releases/tag/{}",
                        OWNER, REPO, tag
                    )
                });
            Ok(ReleaseInfo {
                tag,
                page_url,
                zip_url,
                size,
                digest,
            })
        }
        Err(api_err) => {
            // Лимит GitHub API или ошибка — пробуем узнать тег по редиректу.
            let tag = tag_from_redirect().map_err(|e| format!("{} ({})", e, api_err))?;
            Ok(ReleaseInfo {
                zip_url: codeload_url(&tag),
                page_url: format!(
                    "https://github.com/{}/{}/releases/tag/{}",
                    OWNER, REPO, tag
                ),
                tag,
                size: 0,
                digest: String::new(),
            })
        }
    }
}

/// Скачивает zip релиза (codeload или asset) с повторами. Возвращает путь к файлу.
pub fn download(
    release: &ReleaseInfo,
    destination: &Path,
    progress: &mut dyn FnMut(u64, u64) -> bool,
) -> Result<(), String> {
    if let Some(parent) = destination.parent() {
        let _ = fs::create_dir_all(parent);
    }
    let mut urls: Vec<String> = vec![release.zip_url.clone()];
    let fallback = format!(
        "https://github.com/{}/{}/archive/refs/tags/{}.zip",
        OWNER, REPO, release.tag
    );
    if !urls.contains(&fallback) {
        urls.push(fallback);
    }
    let mut last_error = String::new();
    for url in &urls {
        for _attempt in 0..2 {
            let downloaded = net::download_file(url, destination, UA, 900, progress);
            match downloaded {
                Ok(size) => {
                    if size < 100_000 {
                        last_error = "скачанный архив слишком мал".to_string();
                    } else if !util::file_starts_with(destination, &[0x50, 0x4B]) {
                        last_error = "скачанный файл не является zip".to_string();
                    } else {
                        let actual = util::sha256_file(destination)?;
                        if !release.digest.is_empty() && url == &release.zip_url {
                            let expected = release
                                .digest
                                .to_lowercase()
                                .trim_start_matches("sha256:")
                                .to_string();
                            if actual != expected {
                                last_error = "SHA-256 архива не совпадает с GitHub".to_string();
                                std::thread::sleep(Duration::from_secs(1));
                                continue;
                            }
                        }
                        return Ok(());
                    }
                }
                Err(e) => {
                    if e == "Скачивание отменено" {
                        return Err(e);
                    }
                    last_error = e;
                }
            }
            std::thread::sleep(Duration::from_secs(1));
        }
    }
    Err(format!("Не удалось скачать обновление: {}", last_error))
}

fn dir_has_general_bats(dir: &Path) -> bool {
    fs::read_dir(dir)
        .map(|rd| {
            rd.flatten().any(|e| {
                let n = e.file_name().to_string_lossy().to_lowercase();
                n.starts_with("general") && n.ends_with(".bat")
            })
        })
        .unwrap_or(false)
}

fn find_zapret_root(dir: &Path, depth: usize) -> Option<PathBuf> {
    let bin_ok = dir.join("bin").join("winws.exe").is_file()
        || dir.join("bin").join("winws2.exe").is_file();
    if bin_ok && dir_has_general_bats(dir) {
        return Some(dir.to_path_buf());
    }
    if depth >= 3 {
        return None;
    }
    let rd = fs::read_dir(dir).ok()?;
    for entry in rd.flatten() {
        let p = entry.path();
        if p.is_dir() {
            if let Some(found) = find_zapret_root(&p, depth + 1) {
                return Some(found);
            }
        }
    }
    None
}

/// Распаковывает архив и находит корень с bin/winws.exe (winws2.exe) и general*.bat.
pub fn extract(archive: &Path, destination: &Path) -> Result<PathBuf, String> {
    util::zip_extract(archive, destination)
        .map_err(|e| format!("Не удалось распаковать архив: {}", e))?;
    find_zapret_root(destination, 0)
        .ok_or_else(|| "В архиве нет bin/winws.exe и general*.bat".to_string())
}

fn copy_file_retry(source: &Path, target: &Path, messages: &mut Vec<String>) -> Result<(), String> {
    let mut last_error = String::new();
    for attempt in 0..30 {
        match fs::copy(source, target) {
            Ok(_) => return Ok(()),
            Err(e) => {
                let locked = e.kind() == std::io::ErrorKind::PermissionDenied
                    || matches!(e.raw_os_error(), Some(5) | Some(32) | Some(33));
                if !locked {
                    return Err(format!(
                        "Не удалось скопировать {}: {}",
                        target.display(),
                        e
                    ));
                }
                last_error = e.to_string();
                if attempt == 0 {
                    messages.push(format!(
                        "Файл занят, ждём освобождения: {}",
                        target
                            .file_name()
                            .map(|n| n.to_string_lossy().to_string())
                            .unwrap_or_default()
                    ));
                }
                if attempt == 10 {
                    messages.push("Файл занят: пробую остановить службу WinDivert".to_string());
                    crate::winws::run_hidden_status("sc", &["stop", "WinDivert"], Duration::from_secs(10));
                }
                std::thread::sleep(Duration::from_millis(500));
            }
        }
    }
    Err(format!(
        "Файл занят другим процессом: {} ({})",
        target.display(),
        last_error
    ))
}

fn collect_items(dir: &Path, base: &Path, out: &mut Vec<(PathBuf, PathBuf, bool)>) -> std::io::Result<()> {
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let p = entry.path();
        let rel = p.strip_prefix(base).unwrap_or(&p).to_path_buf();
        let is_dir = entry.file_type()?.is_dir();
        out.push((p.clone(), rel, is_dir));
        if is_dir {
            collect_items(&p, base, out)?;
        }
    }
    Ok(())
}

fn merge_user_file(path: &Path, previous_text: &str) {
    let current = util::read_text_lossy(path);
    let known: HashSet<String> = current
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| l.trim().to_lowercase())
        .collect();
    let extra: Vec<&str> = previous_text
        .lines()
        .filter(|l| !l.trim().is_empty() && !known.contains(&l.trim().to_lowercase()))
        .collect();
    if extra.is_empty() {
        return;
    }
    let mut add = String::new();
    let last_non_empty = current
        .lines()
        .last()
        .map(|l| !l.trim().is_empty())
        .unwrap_or(false);
    if last_non_empty {
        add.push('\n');
    }
    add.push_str(&extra.join("\n"));
    add.push('\n');
    use std::io::Write;
    if let Ok(mut f) = fs::OpenOptions::new().append(true).open(path) {
        let _ = f.write_all(add.as_bytes());
    }
}

/// Устанавливает новую версию поверх root, сохраняя пользовательские списки.
/// Возвращает (папка резервной копии, сообщения).
pub fn install_release(
    root: &Path,
    source: &Path,
    backup_root: &Path,
) -> Result<(PathBuf, Vec<String>), String> {
    let mut messages: Vec<String> = Vec::new();
    if !source.join("bin").join("winws.exe").is_file()
        && !source.join("bin").join("winws2.exe").is_file()
    {
        return Err("В новой версии нет bin/winws.exe".to_string());
    }
    if !dir_has_general_bats(source) {
        return Err("В новой версии нет general*.bat".to_string());
    }

    let stamp = util::now_stamp();
    let root_name = root
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_else(|| "zapret".to_string());
    let backup = backup_root.join(format!("zapret-{}-{}", root_name, stamp));
    fs::create_dir_all(backup_root).map_err(|e| e.to_string())?;
    util::copy_dir_all(root, &backup)
        .map_err(|e| format!("Не удалось создать резервную копию: {}", e))?;
    messages.push(format!("Резервная копия: {}", backup.display()));

    let preserved: Vec<(String, String)> = USER_FILES
        .iter()
        .map(|name| {
            (
                name.to_string(),
                util::read_text_lossy(&root.join("lists").join(name)),
            )
        })
        .collect();
    let game_filter = root.join("utils").join("game_filter.enabled");
    let game_filter_data = fs::read(&game_filter).ok();

    let mut items: Vec<(PathBuf, PathBuf, bool)> = Vec::new();
    collect_items(source, source, &mut items)
        .map_err(|e| format!("Не удалось прочитать архив: {}", e))?;

    let mut copied = 0usize;
    let copy_result: Result<(), String> = (|| {
        for (src, rel, is_dir) in &items {
            let target = root.join(rel);
            if *is_dir {
                fs::create_dir_all(&target)
                    .map_err(|e| format!("Не удалось создать папку {}: {}", target.display(), e))?;
                continue;
            }
            if target.is_file() && util::files_equal(src, &target) {
                continue;
            }
            if let Some(parent) = target.parent() {
                fs::create_dir_all(parent).map_err(|e| {
                    format!("Не удалось создать папку {}: {}", parent.display(), e)
                })?;
            }
            copy_file_retry(src, &target, &mut messages)?;
            copied += 1;
        }
        // Удаляем устаревшие general*.bat, которых нет в новой версии.
        let src_bats: HashSet<String> = fs::read_dir(source)
            .map(|rd| {
                rd.flatten()
                    .map(|e| e.file_name().to_string_lossy().to_lowercase())
                    .filter(|n| n.starts_with("general") && n.ends_with(".bat"))
                    .collect()
            })
            .unwrap_or_default();
        if let Ok(rd) = fs::read_dir(root) {
            for entry in rd.flatten() {
                let n = entry.file_name().to_string_lossy().to_lowercase();
                if n.starts_with("general") && n.ends_with(".bat") && !src_bats.contains(&n) {
                    let _ = fs::remove_file(entry.path());
                }
            }
        }
        Ok(())
    })();

    if let Err(err) = copy_result {
        messages.push(format!("Установка не удалась, файлы в резервной копии: {}", err));
        if util::copy_dir_all(&backup, root).is_ok() {
            messages.push("Выполнен откат из резервной копии".to_string());
        }
        return Err(err);
    }

    for (name, previous) in &preserved {
        if !previous.trim().is_empty() {
            merge_user_file(&root.join("lists").join(name), previous);
        }
    }
    if let Some(data) = game_filter_data {
        let _ = fs::create_dir_all(root.join("utils"));
        let _ = fs::write(&game_filter, data);
    }
    messages.push(format!("Обновлено файлов: {}", copied));
    prune_backups(backup_root, 3);
    Ok((backup, messages))
}

/// Папки бэкапов, свежие сверху.
pub fn list_backups(backup_root: &Path) -> Vec<PathBuf> {
    let mut items: Vec<(SystemTime, PathBuf)> = fs::read_dir(backup_root)
        .map(|rd| {
            rd.flatten()
                .map(|e| e.path())
                .filter(|p| p.is_dir())
                .map(|p| {
                    let m = fs::metadata(&p)
                        .and_then(|m| m.modified())
                        .unwrap_or(SystemTime::UNIX_EPOCH);
                    (m, p)
                })
                .collect()
        })
        .unwrap_or_default();
    items.sort_by(|a, b| b.0.cmp(&a.0));
    items.into_iter().map(|(_, p)| p).collect()
}

pub fn prune_backups(backup_root: &Path, keep: usize) {
    for stale in list_backups(backup_root).into_iter().skip(keep) {
        util::remove_dir_quiet(&stale);
    }
}

/// Возвращает файлы zapret из резервной копии.
pub fn restore_backup(root: &Path, backup: &Path) -> Result<Vec<String>, String> {
    let has_exe = backup.join("bin").join("winws.exe").is_file()
        || backup.join("bin").join("winws2.exe").is_file();
    if !has_exe {
        return Err(format!(
            "В резервной копии нет bin\\winws.exe: {}",
            backup.display()
        ));
    }
    if !dir_has_general_bats(backup) {
        return Err(format!(
            "В резервной копии нет general*.bat: {}",
            backup.display()
        ));
    }
    util::copy_dir_all(backup, root)
        .map_err(|e| format!("Не удалось восстановить резервную копию: {}", e))?;
    Ok(vec![format!(
        "Восстановлено из резервной копии: {}",
        backup.display()
    )])
}
