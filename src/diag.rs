//! Диагностический архив: логи, конфиг без имени пользователя, selftest, система.

use std::fs::{self, File};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use winreg::enums::*;
use winreg::RegKey;

use crate::config::Config;
use crate::paths;
use crate::probes;
use crate::strategies::Strategy;
use crate::util;

fn recent(dir: &Path, prefix: &str, limit: usize, days: u64) -> Vec<PathBuf> {
    let cutoff = SystemTime::now()
        .checked_sub(Duration::from_secs(days * 86400))
        .unwrap_or(SystemTime::UNIX_EPOCH);
    let mut files: Vec<(SystemTime, PathBuf)> = fs::read_dir(dir)
        .map(|rd| {
            rd.flatten()
                .map(|e| e.path())
                .filter(|p| {
                    p.is_file()
                        && p.file_name()
                            .map(|n| n.to_string_lossy().starts_with(prefix))
                            .unwrap_or(false)
                })
                .filter_map(|p| {
                    let m = fs::metadata(&p).and_then(|m| m.modified()).ok()?;
                    if m >= cutoff {
                        Some((m, p))
                    } else {
                        None
                    }
                })
                .collect()
        })
        .unwrap_or_default();
    files.sort_by(|a, b| b.0.cmp(&a.0));
    files.into_iter().take(limit).map(|(_, p)| p).collect()
}

fn redact(text: &str, home: &str, user: &str) -> String {
    let mut t = text.to_string();
    if !home.is_empty() {
        t = t.replace(home, "%USERPROFILE%");
    }
    if user.len() >= 3 {
        t = t.replace(user, "<user>");
    }
    t
}

fn windows_info() -> String {
    let hklm = RegKey::predef(HKEY_LOCAL_MACHINE);
    if let Ok(key) = hklm.open_subkey(r"SOFTWARE\Microsoft\Windows NT\CurrentVersion") {
        let product: String = key.get_value("ProductName").unwrap_or_default();
        let build: String = key.get_value("CurrentBuild").unwrap_or_default();
        let disp: String = key.get_value("DisplayVersion").unwrap_or_default();
        let text = format!("{} {} (build {})", product, disp, build);
        return text.trim().to_string();
    }
    "Windows".to_string()
}

pub fn build_diagnostics(
    destination: &Path,
    config: &Config,
    root: Option<&Path>,
    strategies: &[Strategy],
    zapret_version: &str,
    notes: &[String],
) -> Result<(), String> {
    if let Some(parent) = destination.parent() {
        let _ = fs::create_dir_all(parent);
    }
    let file = File::create(destination).map_err(|e| e.to_string())?;
    let mut zip = zip::ZipWriter::new(file);
    let logs_dir = paths::logs_dir();
    for path in recent(&logs_dir, "manager-", 7, 7) {
        if let Ok(data) = fs::read(&path) {
            let name = format!(
                "logs/{}",
                path.file_name().unwrap_or_default().to_string_lossy()
            );
            util::zip_write_bytes(&mut zip, &name, &data)?;
        }
    }
    for path in recent(&logs_dir, "winws-", 20, 7) {
        if let Ok(data) = fs::read(&path) {
            let name = format!(
                "logs/{}",
                path.file_name().unwrap_or_default().to_string_lossy()
            );
            util::zip_write_bytes(&mut zip, &name, &data)?;
        }
    }

    let home = std::env::var("USERPROFILE").unwrap_or_default();
    let user = std::env::var("USERNAME").unwrap_or_default();

    let cfg_json = serde_json::to_string_pretty(config).unwrap_or_default();
    util::zip_write_bytes(
        &mut zip,
        "config-redacted.json",
        redact(&cfg_json, &home, &user).as_bytes(),
    )?;

    let base = probes::base_internet_ok(2.0, 0.0);
    let mut report_text = format!("Интернет: {}", if base { "есть" } else { "НЕТ" });
    if base {
        let report = probes::check_targets(root, 4.0, true, true);
        report_text.push('\n');
        report_text.push_str(&report.summary());
        for item in &report.results {
            report_text.push_str(&format!(
                "\n{}: {} {} мс {} {} {}",
                item.name,
                if item.ok { "OK" } else { "FAIL" },
                item.ms
                    .map(|v| v.to_string())
                    .unwrap_or_else(|| "-".to_string()),
                item.status
                    .map(|c| c.to_string())
                    .unwrap_or_else(|| "-".to_string()),
                item.url,
                item.error
            ));
        }
    }
    util::zip_write_bytes(
        &mut zip,
        "selftest.txt",
        redact(&report_text, &home, &user).as_bytes(),
    )?;

    let mut lines: Vec<String> = vec![
        format!("Zapret Manager RS {}", paths::APP_VERSION),
        format!("Windows: {}", windows_info()),
        format!(
            "exe: {}",
            std::env::current_exe()
                .map(|p| p.display().to_string())
                .unwrap_or_default()
        ),
        format!("data: {}", paths::data_dir().display()),
        format!(
            "zapret root: {}",
            root.map(|p| p.display().to_string())
                .unwrap_or_else(|| "не найдена".to_string())
        ),
        format!(
            "zapret version: {}",
            if zapret_version.is_empty() {
                "неизвестно"
            } else {
                zapret_version
            }
        ),
        format!("strategies: {}", strategies.len()),
        format!(
            "BCU: {}",
            crate::bcu::find_executable()
                .map(|p| p.display().to_string())
                .unwrap_or_else(|| "нет".to_string())
        ),
        format!(
            "Discord: {}",
            crate::discord::find_executable()
                .map(|p| p.display().to_string())
                .unwrap_or_else(|| "нет".to_string())
        ),
        format!("Force TCP (настройка): {}", config.settings.force_tcp),
        format!("Автозапуск (задача): {}", crate::autostart::is_enabled()),
        format!(
            "Python-менеджер запущен: {}",
            !crate::winws::python_manager_pids().is_empty()
        ),
        String::new(),
    ];
    lines.extend(notes.iter().cloned());
    util::zip_write_bytes(
        &mut zip,
        "system.txt",
        redact(&lines.join("\n"), &home, &user).as_bytes(),
    )?;

    let mut slines: Vec<String> = Vec::new();
    for s in strategies {
        let mut w = s.warnings.join("; ");
        if !s.validation_errors.is_empty() {
            w.push_str(&format!(" [невалидна: {}]", s.validation_errors.join("; ")));
        }
        slines.push(format!(
            "{} | {} | {} арг. | {}",
            s.name,
            s.exe_name,
            s.args.len(),
            w
        ));
    }
    util::zip_write_bytes(
        &mut zip,
        "strategies.txt",
        redact(&slines.join("\n"), &home, &user).as_bytes(),
    )?;

    zip.finish().map_err(|e| e.to_string())?;
    Ok(())
}
