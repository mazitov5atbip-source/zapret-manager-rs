//! Подготовка списков zapret: домены сервисов, «Мои адреса», исключения, RuTracker.
//! Порт core/service_lists.py — маркеры и формат файлов совпадают с Python-версией.

use std::collections::HashSet;
use std::fs;
use std::path::Path;

use crate::util::{read_text_lossy, write_text};

pub const SERVICE_MARKER: &str = "# zapret-manager: Telegram, WhatsApp, Instagram";
pub const EXCLUDE_MARKER: &str = "# zapret-manager: служебные домены Microsoft/Minecraft";
pub const RUTRACKER_START: &str = "# zapret-manager: rutracker (start)";
pub const RUTRACKER_END: &str = "# zapret-manager: rutracker (end)";
pub const RUTRACKER_DOMAINS: [&str; 2] = ["rutracker.net", "rutracker.org"];
pub const SITES_START: &str = "# zapret-manager: custom sites (start)";
pub const SITES_END: &str = "# zapret-manager: custom sites (end)";
pub const EXCLUDED_START: &str = "# zapret-manager: excluded sites (start)";
pub const EXCLUDED_END: &str = "# zapret-manager: excluded sites (end)";
pub const IPSET_PLACEHOLDER: &str = "203.0.113.113/32";

pub const SAFE_EXCLUDE_DOMAINS: [&str; 3] = [
    "minecraftservices.com",
    "mojang.com",
    "minecraft-services.net",
];

pub const SERVICE_DOMAINS: [&str; 18] = [
    "telegram.org",
    "telegram.me",
    "t.me",
    "tdesktop.com",
    "web.telegram.org",
    "api.telegram.org",
    "whatsapp.com",
    "whatsapp.net",
    "web.whatsapp.com",
    "static.whatsapp.net",
    "mmg.whatsapp.net",
    "wa.me",
    "instagram.com",
    "www.instagram.com",
    "i.instagram.com",
    "cdninstagram.com",
    "scontent.cdninstagram.com",
    "instagramstatic-a.akamaihd.net",
];

pub const CORE_SERVICE_DOMAINS: [&str; 14] = [
    "youtube.com",
    "youtu.be",
    "googlevideo.com",
    "ytimg.com",
    "youtubei.googleapis.com",
    "youtube-nocookie.com",
    "youtubekids.com",
    "discord.com",
    "discord.gg",
    "discordapp.com",
    "discordapp.net",
    "discord.media",
    "discordcdn.com",
    "discordstatus.com",
];

pub const REQUIRED_GOOGLE_DOMAINS: [&str; 16] = [
    "youtube.com",
    "youtu.be",
    "googlevideo.com",
    "ytimg.com",
    "youtubei.googleapis.com",
    "youtube-nocookie.com",
    "youtubekids.com",
    "youtube.googleapis.com",
    "youtubeembeddedplayer.googleapis.com",
    "youtube-ui.l.google.com",
    "wide-youtube.l.google.com",
    "yt-video-upload.l.google.com",
    "ytimg.l.google.com",
    "yt3.ggpht.com",
    "yt4.ggpht.com",
    "jnn-pa.googleapis.com",
];

pub const REQUIRED_GENERAL_DOMAINS: [&str; 8] = [
    "discord.com",
    "discord.gg",
    "discordapp.com",
    "discordapp.net",
    "discord.media",
    "discordcdn.com",
    "discordattachments.com",
    "discordstatus.com",
];

pub fn is_core_service_domain(domain: &str) -> bool {
    let value = domain.trim().to_lowercase();
    let value = value.trim_start_matches(['^', '!']).trim_end_matches('.');
    if value.is_empty() {
        return false;
    }
    CORE_SERVICE_DOMAINS.iter().any(|core| {
        value == *core || value.ends_with(&format!(".{}", core))
    })
}

/// Приводит ссылку/домен к виду для hostlist: example.com.
pub fn normalize_site(value: &str) -> Option<String> {
    let mut text = value.trim().to_string();
    if text.is_empty() {
        return None;
    }
    if !text.contains("://") {
        text = format!("http://{}", text);
    }
    let (_, rest) = text.split_once("://")?;
    let host_end = rest
        .find(|c| c == '/' || c == '?' || c == '#')
        .unwrap_or(rest.len());
    let mut host = &rest[..host_end];
    if let Some((_, after)) = host.rsplit_once('@') {
        host = after;
    }
    if host.starts_with('[') {
        return None; // IPv6 не поддерживаем в hostlist
    }
    if let Some((h, _port)) = host.rsplit_once(':') {
        host = h;
    }
    if host.contains(':') {
        return None;
    }
    let mut host = host.trim_end_matches('.').to_lowercase();
    if let Some(stripped) = host.strip_prefix("www.") {
        host = stripped.to_string();
    }
    if host.is_empty() {
        return None;
    }
    if !host.is_ascii() {
        match idna::domain_to_ascii(&host) {
            Ok(ascii) => host = ascii,
            Err(_) => return None,
        }
    }
    let labels: Vec<&str> = host.split('.').collect();
    if labels.len() < 2 {
        return None;
    }
    if labels.iter().all(|l| !l.is_empty() && l.chars().all(|c| c.is_ascii_digit())) {
        return None;
    }
    for label in &labels {
        if label.is_empty() || label.len() > 63 {
            return None;
        }
        if label.starts_with('-') || label.ends_with('-') {
            return None;
        }
        if !label
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
        {
            return None;
        }
    }
    Some(host)
}

/// Делит список исключений на (допустимые, запрещённые основные сервисы).
pub fn filter_excluded_sites(sites: &[String]) -> (Vec<String>, Vec<String>) {
    let mut allowed: Vec<String> = Vec::new();
    let mut blocked: Vec<String> = Vec::new();
    for item in sites {
        let domain = normalize_site(item).unwrap_or_else(|| item.trim().to_lowercase());
        if domain.is_empty() {
            continue;
        }
        if is_core_service_domain(&domain) {
            blocked.push(domain);
        } else if !allowed.contains(&domain) {
            allowed.push(domain);
        }
    }
    (allowed, blocked)
}

fn append_lines(path: &Path, lines_to_add: &[String], marker: Option<&str>) -> Result<usize, String> {
    let text = if path.is_file() { read_text_lossy(path) } else { String::new() };
    let existing: HashSet<String> = text.lines().map(|l| l.trim().to_lowercase()).collect();
    let missing: Vec<String> = lines_to_add
        .iter()
        .filter(|d| !existing.contains(&d.to_lowercase()))
        .cloned()
        .collect();
    if missing.is_empty() {
        return Ok(0);
    }
    let mut block = String::new();
    if !text.trim().is_empty() {
        block.push('\n');
    }
    if let Some(marker) = marker {
        if !text.contains(marker) {
            block.push_str(marker);
            block.push('\n');
        }
    }
    block.push_str(&missing.join("\n"));
    block.push('\n');
    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    use std::io::Write;
    let mut file = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .map_err(|e| e.to_string())?;
    file.write_all(block.as_bytes()).map_err(|e| e.to_string())?;
    Ok(missing.len())
}

pub fn ensure_required_domains(root: &Path) -> Vec<String> {
    let lists_dir = root.join("lists");
    let mut messages: Vec<String> = Vec::new();
    for (filename, domains, label) in [
        ("list-google.txt", &REQUIRED_GOOGLE_DOMAINS[..], "YouTube"),
        ("list-general.txt", &REQUIRED_GENERAL_DOMAINS[..], "Discord"),
    ] {
        let lines: Vec<String> = domains.iter().map(|s| s.to_string()).collect();
        match append_lines(&lists_dir.join(filename), &lines, None) {
            Ok(count) if count > 0 => messages.push(format!(
                "Список {}: добавлено {} обязательных доменов {}",
                filename, count, label
            )),
            Ok(_) => {}
            Err(e) => messages.push(format!("Не удалось обновить {}: {}", filename, e)),
        }
    }
    messages
}

/// Убирает YouTube/Discord из list-exclude-user.txt.
pub fn strip_core_exclusions(root: &Path) -> Option<String> {
    let path = root.join("lists").join("list-exclude-user.txt");
    if !path.is_file() {
        return None;
    }
    let text = read_text_lossy(&path);
    let mut kept: Vec<String> = Vec::new();
    let mut removed: Vec<String> = Vec::new();
    for line in text.lines() {
        let value = line.trim().to_lowercase();
        let value = value.trim_start_matches(['^', '!']);
        if !value.is_empty() && !value.starts_with('#') && is_core_service_domain(value) {
            removed.push(value.to_string());
            continue;
        }
        kept.push(line.to_string());
    }
    if removed.is_empty() {
        return None;
    }
    let new_text = format!("{}\n", kept.join("\n").trim_end());
    if let Err(e) = write_text(&path, &new_text) {
        return Some(format!(
            "Не удалось убрать основные сервисы из list-exclude-user.txt: {}",
            e
        ));
    }
    let mut unique: Vec<String> = Vec::new();
    for item in removed {
        if !unique.contains(&item) {
            unique.push(item);
        }
    }
    Some(format!(
        "Из list-exclude-user.txt убраны основные сервисы (нельзя исключать из обхода): {}",
        unique.join(", ")
    ))
}

pub fn build_warnings(root: &Path) -> Vec<String> {
    let mut warnings: Vec<String> = Vec::new();
    let lists_dir = root.join("lists");
    let ipset_path = lists_dir.join("ipset-all.txt");
    let backup = lists_dir.join("ipset-all.txt.backup");
    let state = ipset_state_at(&ipset_path);
    if state == "none" && !backup.is_file() {
        warnings.push(
            "IPSet-список — заглушка, а ipset-all.txt.backup не найден: IP-профили не работают. Обновите списки в оригинальном zapret.".to_string(),
        );
    }
    if !root.join("bin").join("winws2.exe").is_file() && !root.join("bin").join("winws.exe").is_file() {
        warnings.push("В папке zapret нет bin\\winws2.exe или bin\\winws.exe.".to_string());
    }
    warnings
}

fn ipset_state_at(path: &Path) -> &'static str {
    let Ok(text) = fs::read_to_string(path) else {
        return "none";
    };
    let trimmed = text.trim();
    if trimmed.is_empty() {
        "any"
    } else if trimmed.contains(IPSET_PLACEHOLDER) && trimmed.len() < 200 {
        "none"
    } else {
        "loaded"
    }
}

fn ensure_domains(
    root: &Path,
    filename: &str,
    domains: &[&str],
    marker: &str,
    ok_message: impl Fn(usize) -> String,
    err_prefix: &str,
) -> Option<String> {
    let path = root.join("lists").join(filename);
    match append_lines(
        &path,
        &domains.iter().map(|s| s.to_string()).collect::<Vec<_>>(),
        Some(marker),
    ) {
        Ok(0) => None,
        Ok(count) => Some(ok_message(count)),
        Err(e) => Some(format!("{}: {}", err_prefix, e)),
    }
}

/// Добавляет домены Telegram/WhatsApp/Instagram в list-general-user.txt.
pub fn ensure_service_domains(root: &Path) -> Option<String> {
    ensure_domains(
        root,
        "list-general-user.txt",
        &SERVICE_DOMAINS,
        SERVICE_MARKER,
        |n| format!("В list-general-user.txt добавлено доменов Telegram/WhatsApp/Instagram: {}", n),
        "Не удалось обновить list-general-user.txt",
    )
}

/// Добавляет домены авторизации Microsoft/Minecraft в list-exclude-user.txt.
pub fn ensure_exclude_domains(root: &Path) -> Option<String> {
    ensure_domains(
        root,
        "list-exclude-user.txt",
        &SAFE_EXCLUDE_DOMAINS,
        EXCLUDE_MARKER,
        |n| format!("В list-exclude-user.txt добавлены домены авторизации Microsoft/Minecraft: {}", n),
        "Не удалось обновить list-exclude-user.txt",
    )
}

fn rewrite_with_block(path: &Path, normalized: &[String], start: &str, end: &str) -> Result<Option<String>, String> {
    let text = if path.is_file() { read_text_lossy(path) } else { String::new() };
    let lines: Vec<&str> = text.lines().collect();
    let has_block = lines.iter().any(|l| l.trim() == start) && lines.iter().any(|l| l.trim() == end);
    if normalized.is_empty() && !has_block {
        return Ok(None);
    }
    let mut cleaned: Vec<String> = Vec::new();
    let mut in_block = false;
    for line in &lines {
        let stripped = line.trim();
        if stripped == start {
            in_block = true;
            continue;
        }
        if stripped == end {
            in_block = false;
            continue;
        }
        if !in_block {
            cleaned.push((*line).to_string());
        }
    }
    if !normalized.is_empty() {
        while cleaned.last().map(|l| l.trim().is_empty()).unwrap_or(false) {
            cleaned.pop();
        }
        cleaned.push(start.to_string());
        cleaned.extend(normalized.iter().cloned());
        cleaned.push(end.to_string());
    }
    let new_text = format!("{}\n", cleaned.join("\n").trim_end());
    if new_text == text {
        return Ok(Some(String::new()));
    }
    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    write_text(path, &new_text).map_err(|e| e.to_string())?;
    Ok(Some(new_text))
}

/// Добавляет/убирает домены rutracker в list-general-user.txt.
pub fn set_rutracker(root: &Path, enabled: bool) -> Option<String> {
    let path = root.join("lists").join("list-general-user.txt");
    let text = if path.is_file() { read_text_lossy(&path) } else { String::new() };
    let lines: Vec<&str> = text.lines().collect();
    let has_block = lines.iter().any(|l| l.trim() == RUTRACKER_START)
        && lines.iter().any(|l| l.trim() == RUTRACKER_END);
    if enabled && has_block {
        return None;
    }
    if !enabled && !has_block {
        return None;
    }
    let mut cleaned: Vec<String> = Vec::new();
    let mut in_block = false;
    for line in &lines {
        let stripped = line.trim();
        if stripped == RUTRACKER_START {
            in_block = true;
            continue;
        }
        if stripped == RUTRACKER_END {
            in_block = false;
            continue;
        }
        if !in_block {
            cleaned.push((*line).to_string());
        }
    }
    if enabled {
        while cleaned.last().map(|l| l.trim().is_empty()).unwrap_or(false) {
            cleaned.pop();
        }
        cleaned.push(RUTRACKER_START.to_string());
        cleaned.extend(RUTRACKER_DOMAINS.iter().map(|s| s.to_string()));
        cleaned.push(RUTRACKER_END.to_string());
    }
    let new_text = format!("{}\n", cleaned.join("\n").trim_end());
    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    if let Err(e) = write_text(&path, &new_text) {
        return Some(format!("Rutracker: не удалось обновить list-general-user.txt: {}", e));
    }
    if enabled {
        Some("Rutracker: домены добавлены в list-general-user.txt".to_string())
    } else {
        Some("Rutracker: домены убраны из list-general-user.txt".to_string())
    }
}

fn normalize_list(sites: &[String]) -> Vec<String> {
    let mut normalized: Vec<String> = Vec::new();
    for item in sites {
        if let Some(domain) = normalize_site(item) {
            if !normalized.contains(&domain) {
                normalized.push(domain);
            }
        }
    }
    normalized
}

/// Пишет пользовательские сайты в list-general-user.txt.
pub fn set_custom_sites(root: &Path, sites: &[String]) -> Option<String> {
    let path = root.join("lists").join("list-general-user.txt");
    let normalized = normalize_list(sites);
    match rewrite_with_block(&path, &normalized, SITES_START, SITES_END) {
        Ok(None) => None,
        Ok(Some(new_text)) => {
            if new_text.is_empty() {
                return None;
            }
            if !normalized.is_empty() {
                Some(format!(
                    "Свои сайты для обхода: обновлён список в list-general-user.txt ({})",
                    normalized.len()
                ))
            } else {
                Some("Свои сайты для обхода: удалены из list-general-user.txt".to_string())
            }
        }
        Err(e) => Some(format!("Свои сайты: не удалось обновить list-general-user.txt: {}", e)),
    }
}

/// Пишет сайты-исключения в list-exclude-user.txt (YouTube/Discord запрещены).
pub fn set_excluded_sites(root: &Path, sites: &[String]) -> Option<String> {
    let path = root.join("lists").join("list-exclude-user.txt");
    let mut normalized: Vec<String> = Vec::new();
    let mut blocked: Vec<String> = Vec::new();
    for item in sites {
        let Some(domain) = normalize_site(item) else {
            continue;
        };
        if normalized.contains(&domain) {
            continue;
        }
        if is_core_service_domain(&domain) {
            blocked.push(domain);
            continue;
        }
        normalized.push(domain);
    }

    let text = if path.is_file() { read_text_lossy(&path) } else { String::new() };
    let lines: Vec<&str> = text.lines().collect();
    let has_block = lines.iter().any(|l| l.trim() == EXCLUDED_START)
        && lines.iter().any(|l| l.trim() == EXCLUDED_END);
    if normalized.is_empty() && !has_block {
        if !blocked.is_empty() {
            return Some(format!("Нельзя исключать из обхода: {}", blocked.join(", ")));
        }
        return None;
    }

    let mut cleaned: Vec<String> = Vec::new();
    let mut in_block = false;
    for line in &lines {
        let stripped = line.trim();
        if stripped == EXCLUDED_START {
            in_block = true;
            continue;
        }
        if stripped == EXCLUDED_END {
            in_block = false;
            continue;
        }
        if !in_block {
            cleaned.push((*line).to_string());
        }
    }
    // На случай, если основные сервисы попали в файл в обход блока приложения.
    cleaned.retain(|line| {
        let s = line.trim();
        if s.is_empty() || s.starts_with('#') {
            return true;
        }
        !is_core_service_domain(s)
    });
    if !normalized.is_empty() {
        while cleaned.last().map(|l| l.trim().is_empty()).unwrap_or(false) {
            cleaned.pop();
        }
        cleaned.push(EXCLUDED_START.to_string());
        cleaned.extend(normalized.iter().cloned());
        cleaned.push(EXCLUDED_END.to_string());
    }
    let new_text = format!("{}\n", cleaned.join("\n").trim_end());
    let note = if blocked.is_empty() {
        String::new()
    } else {
        format!("; нельзя исключать из обхода: {}", blocked.join(", "))
    };
    if new_text == text {
        if !blocked.is_empty() {
            return Some(format!("Нельзя исключать из обхода: {}", blocked.join(", ")));
        }
        return None;
    }
    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    if let Err(e) = write_text(&path, &new_text) {
        return Some(format!(
            "Исключённые сайты: не удалось обновить list-exclude-user.txt: {}",
            e
        ));
    }
    if !normalized.is_empty() {
        Some(format!(
            "Исключённые сайты: обновлён list-exclude-user.txt ({}){}",
            normalized.len(),
            note
        ))
    } else {
        Some(format!("Исключённые сайты: удалены из list-exclude-user.txt{}", note))
    }
}
