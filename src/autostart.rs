//! Автозапуск через Планировщик заданий Windows с наивысшими правами (без UAC).

use std::os::windows::process::CommandExt;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

const TASK_NAME: &str = "ZapretManagerRS";
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

fn run(args: &[String], timeout_secs: u64) -> (Option<i32>, String) {
    let mut cmd = Command::new("schtasks");
    cmd.args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .creation_flags(CREATE_NO_WINDOW);
    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => return (None, e.to_string()),
    };
    let started = Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(_status)) => break,
            Ok(None) => {
                if started.elapsed() > Duration::from_secs(timeout_secs) {
                    let _ = child.kill();
                    let _ = child.wait();
                    return (None, "schtasks не ответил вовремя".to_string());
                }
                std::thread::sleep(Duration::from_millis(50));
            }
            Err(e) => return (None, e.to_string()),
        }
    }
    let output = child.wait_with_output().ok();
    let Some(output) = output else {
        return (Some(-1), String::new());
    };
    let mut raw = output.stdout;
    raw.extend_from_slice(&output.stderr);
    let text = if raw.starts_with(&[0xFF, 0xFE]) {
        let units: Vec<u16> = raw[2..]
            .chunks_exact(2)
            .map(|c| u16::from_le_bytes([c[0], c[1]]))
            .collect();
        String::from_utf16_lossy(&units)
    } else if raw.starts_with(&[0xEF, 0xBB, 0xBF]) {
        String::from_utf8_lossy(&raw[3..]).into_owned()
    } else {
        String::from_utf8_lossy(&raw).into_owned()
    };
    (output.status.code(), text.trim().to_string())
}

fn current_exe_string() -> String {
    std::env::current_exe()
        .map(|p| p.display().to_string())
        .unwrap_or_default()
}

fn task_command() -> String {
    format!("\"{}\"", current_exe_string())
}

pub fn is_enabled() -> bool {
    let args = vec![
        "/Query".to_string(),
        "/TN".to_string(),
        TASK_NAME.to_string(),
    ];
    run(&args, 15).0 == Some(0)
}

/// Проверяет, что задача указывает именно на текущий exe.
pub fn is_current() -> bool {
    if !is_enabled() {
        return false;
    }
    let args = vec![
        "/Query".to_string(),
        "/TN".to_string(),
        TASK_NAME.to_string(),
        "/XML".to_string(),
    ];
    let (code, xml) = run(&args, 15);
    if code != Some(0) {
        return false;
    }
    let exe = current_exe_string().to_lowercase();
    xml.to_lowercase().contains(&exe)
}

pub fn enable() -> (bool, String) {
    let command = task_command();
    let args = vec![
        "/Create".to_string(),
        "/TN".to_string(),
        TASK_NAME.to_string(),
        "/TR".to_string(),
        command.clone(),
        "/SC".to_string(),
        "ONLOGON".to_string(),
        "/RL".to_string(),
        "HIGHEST".to_string(),
        "/DELAY".to_string(),
        "0000:15".to_string(),
        "/F".to_string(),
    ];
    let (code, output) = run(&args, 20);
    if code == Some(0) {
        return (true, "Автозапуск включён (Планировщик заданий, наивысшие права)".to_string());
    }
    let args2 = vec![
        "/Create".to_string(),
        "/TN".to_string(),
        TASK_NAME.to_string(),
        "/TR".to_string(),
        command,
        "/SC".to_string(),
        "ONLOGON".to_string(),
        "/RL".to_string(),
        "HIGHEST".to_string(),
        "/F".to_string(),
    ];
    let (code2, output2) = run(&args2, 20);
    if code2 == Some(0) {
        return (true, "Автозапуск включён (без задержки)".to_string());
    }
    let detail = if !output2.is_empty() { output2 } else { output };
    (false, format!("schtasks завершился с ошибкой: {}", detail))
}

pub fn disable() -> (bool, String) {
    if !is_enabled() {
        return (true, "Автозапуск уже выключен".to_string());
    }
    let args = vec![
        "/Delete".to_string(),
        "/TN".to_string(),
        TASK_NAME.to_string(),
        "/F".to_string(),
    ];
    let (code, output) = run(&args, 20);
    if code == Some(0) {
        (true, "Автозапуск выключен".to_string())
    } else {
        (false, format!("Не удалось удалить задачу: {}", output))
    }
}

/// Пересоздаёт задачу, если она указывает на старый путь к exe.
pub fn repair_if_needed() -> (bool, String) {
    if is_current() {
        return (true, "Автозапуск актуален".to_string());
    }
    enable()
}
