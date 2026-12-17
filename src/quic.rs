//! Force TCP: отключение QUIC (UDP 443) для браузеров.
//!
//! Chromium-браузеры: политика QuicAllowed=0 в HKLM. Firefox: правило брандмауэра.
//! При выключении всё снимается.

use std::os::windows::process::CommandExt;
use std::path::PathBuf;
use std::process::{Command, Stdio};

use winreg::enums::*;
use winreg::RegKey;

const CREATE_NO_WINDOW: u32 = 0x0800_0000;
const RULE_PREFIX: &str = "ZapretManager-RS-QUIC";

const POLICY_KEYS: [(&str, &str); 6] = [
    ("Chrome", r"SOFTWARE\Policies\Google\Chrome"),
    ("Edge", r"SOFTWARE\Policies\Microsoft\Edge"),
    ("Brave", r"SOFTWARE\Policies\BraveSoftware\Brave"),
    ("Vivaldi", r"SOFTWARE\Policies\Vivaldi"),
    ("Opera", r"SOFTWARE\Policies\Opera Software\Opera"),
    ("Yandex", r"SOFTWARE\Policies\YandexBrowser"),
];

fn local_appdata() -> String {
    std::env::var("LOCALAPPDATA").unwrap_or_default()
}

fn browser_paths() -> Vec<(&'static str, Vec<PathBuf>)> {
    let local = local_appdata();
    vec![
        (
            "Chrome",
            vec![
                PathBuf::from(r"C:\Program Files\Google\Chrome\Application\chrome.exe"),
                PathBuf::from(r"C:\Program Files (x86)\Google\Chrome\Application\chrome.exe"),
            ],
        ),
        (
            "Edge",
            vec![
                PathBuf::from(r"C:\Program Files (x86)\Microsoft\Edge\Application\msedge.exe"),
                PathBuf::from(r"C:\Program Files\Microsoft\Edge\Application\msedge.exe"),
            ],
        ),
        (
            "Firefox",
            vec![
                PathBuf::from(r"C:\Program Files\Mozilla Firefox\firefox.exe"),
                PathBuf::from(r"C:\Program Files (x86)\Mozilla Firefox\firefox.exe"),
            ],
        ),
        (
            "Brave",
            vec![PathBuf::from(
                r"C:\Program Files\BraveSoftware\Brave-Browser\Application\brave.exe",
            )],
        ),
        (
            "Opera",
            vec![
                PathBuf::from(&local).join(r"Programs\Opera\opera.exe"),
                PathBuf::from(r"C:\Program Files\Opera\opera.exe"),
            ],
        ),
        (
            "Vivaldi",
            vec![
                PathBuf::from(&local).join(r"Vivaldi\Application\vivaldi.exe"),
                PathBuf::from(r"C:\Program Files\Vivaldi\Application\vivaldi.exe"),
            ],
        ),
        (
            "Yandex",
            vec![PathBuf::from(local).join(r"Yandex\YandexBrowser\Application\browser.exe")],
        ),
    ]
}

fn browser_exe(name: &str) -> Option<PathBuf> {
    browser_paths()
        .into_iter()
        .find(|(n, _)| *n == name)
        .and_then(|(_, paths)| paths.into_iter().find(|p| p.is_file()))
}

pub fn detect_browsers() -> Vec<(String, String)> {
    let mut found: Vec<(String, String)> = Vec::new();
    for (name, paths) in browser_paths() {
        if let Some(path) = paths.into_iter().find(|p| p.is_file()) {
            found.push((name.to_string(), path.display().to_string()));
        }
    }
    found
}

fn is_installed(name: &str) -> bool {
    browser_exe(name).is_some()
}

fn netsh(args: &[&str]) -> (i32, String) {
    let output = Command::new("netsh")
        .arg("advfirewall")
        .arg("firewall")
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .creation_flags(CREATE_NO_WINDOW)
        .output();
    match output {
        Ok(out) => {
            let text = String::from_utf8_lossy(&out.stderr).trim().to_string();
            (out.status.code().unwrap_or(-1), text)
        }
        Err(e) => (-1, e.to_string()),
    }
}

fn set_policy(key: &str, enabled: bool) -> bool {
    let hklm = RegKey::predef(HKEY_LOCAL_MACHINE);
    let Ok((sub, _)) = hklm.create_subkey(key) else {
        return false;
    };
    if enabled {
        sub.set_value("QuicAllowed", &0u32).is_ok()
    } else {
        match sub.delete_value("QuicAllowed") {
            Ok(()) => true,
            Err(e) => e.kind() == std::io::ErrorKind::NotFound,
        }
    }
}

/// Возвращает сообщения (уровень, текст) для журнала.
pub fn apply(enabled: bool) -> Vec<(&'static str, String)> {
    let mut msgs: Vec<(&'static str, String)> = Vec::new();

    // Убираем правило брандмауэра (остаётся только для Firefox).
    let rule = format!("{}-Firefox", RULE_PREFIX);
    let _ = netsh(&["delete", "rule", &format!("name={}", rule)]);

    let mut applied: Vec<&str> = Vec::new();
    let mut failed: Vec<&str> = Vec::new();
    for (name, key) in POLICY_KEYS {
        if enabled && !is_installed(name) {
            continue;
        }
        if set_policy(key, enabled) {
            applied.push(name);
        } else if enabled {
            failed.push(name);
        }
    }
    if !failed.is_empty() {
        msgs.push((
            "WARN",
            format!(
                "Force TCP: политика QUIC не применена для {} (нужны права администратора)",
                failed.join(", ")
            ),
        ));
    }
    if !enabled {
        msgs.push(("INFO", "Force TCP выключен: политика QUIC снята".to_string()));
        return msgs;
    }
    if !applied.is_empty() {
        msgs.push((
            "INFO",
            format!(
                "Force TCP: QuicAllowed=0 для {}. Перезапустите браузер.",
                applied.join(", ")
            ),
        ));
    }

    // Firefox не умеет QuicAllowed через реестр — правило брандмауэра.
    if let Some(exe) = browser_exe("Firefox") {
        let rule = format!("{}-Firefox", RULE_PREFIX);
        let program = format!("program={}", exe.display());
        let name_arg = format!("name={}", rule);
        let (code, output) = netsh(&[
            "add",
            "rule",
            &name_arg,
            "dir=out",
            "action=block",
            "protocol=UDP",
            "remoteport=443",
            &program,
            "enable=yes",
            "profile=any",
        ]);
        if code == 0 {
            msgs.push((
                "INFO",
                "Force TCP: QUIC (UDP 443) заблокирован для Firefox".to_string(),
            ));
        } else {
            msgs.push((
                "WARN",
                format!(
                    "Force TCP: не удалось для Firefox: {}",
                    output.chars().take(140).collect::<String>()
                ),
            ));
        }
    }
    msgs
}
