//! HTTP-загрузки: JSON API GitHub, скачивание файлов с прогрессом и отменой.

use std::fs::{self, File};
use std::io::{Read, Write};
use std::path::Path;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use crate::probes::short_error_text;

fn tls_connector() -> Arc<native_tls::TlsConnector> {
    static TLS: OnceLock<Arc<native_tls::TlsConnector>> = OnceLock::new();
    TLS.get_or_init(|| {
        Arc::new(
            native_tls::TlsConnector::builder()
                .build()
                .unwrap_or_else(|_| native_tls::TlsConnector::new().expect("TLS-коннектор")),
        )
    })
    .clone()
}

pub fn build_agent(
    ua: &str,
    overall_secs: Option<u64>,
    connect_secs: u64,
    read_secs: u64,
    redirects: u32,
) -> ureq::Agent {
    let mut b = ureq::AgentBuilder::new()
        .tls_connector(tls_connector())
        .try_proxy_from_env(false)
        .timeout_connect(Duration::from_secs(connect_secs))
        .timeout_read(Duration::from_secs(read_secs))
        .timeout_write(Duration::from_secs(read_secs))
        .redirects(redirects)
        .user_agent(ua);
    if let Some(secs) = overall_secs {
        b = b.timeout(Duration::from_secs(secs));
    }
    b.build()
}

fn map_ureq_error(err: ureq::Error) -> String {
    match err {
        ureq::Error::Status(code, _) => format!("HTTP {}", code),
        other => short_error_text(&other.to_string()),
    }
}

/// GET текста/JSON с общим таймаутом.
pub fn fetch_text(
    url: &str,
    ua: &str,
    accept: Option<&str>,
    overall_secs: u64,
) -> Result<String, String> {
    let agent = build_agent(ua, Some(overall_secs), 15, 15, 5);
    let mut req = agent.get(url);
    if let Some(accept) = accept {
        req = req.set("Accept", accept);
    }
    let resp = req.call().map_err(map_ureq_error)?;
    let mut text = String::new();
    resp.into_reader()
        .take(8 * 1024 * 1024)
        .read_to_string(&mut text)
        .map_err(|e| short_error_text(&e.to_string()))?;
    Ok(text)
}

pub fn fetch_json(url: &str, ua: &str) -> Result<serde_json::Value, String> {
    let text = fetch_text(url, ua, Some("application/vnd.github+json"), 15)?;
    serde_json::from_str(&text).map_err(|e| format!("некорректный JSON: {}", e))
}

/// Возвращает итоговый URL после редиректов (без скачивания тела).
pub fn resolve_effective_url(url: &str, ua: &str, timeout_secs: u64) -> Result<(u16, String), String> {
    let agent = build_agent(ua, Some(timeout_secs), 15, 15, 8);
    match agent.get(url).call() {
        Ok(resp) => Ok((resp.status(), resp.get_url().to_string())),
        Err(ureq::Error::Status(code, resp)) => Ok((code, resp.get_url().to_string())),
        Err(ureq::Error::Transport(t)) => Err(short_error_text(&t.to_string())),
    }
}

/// Скачивает URL в файл. progress(received, total) -> false отменяет загрузку.
/// При ошибке/отмене частичный файл удаляется.
pub fn download_file(
    url: &str,
    dest: &Path,
    ua: &str,
    overall_timeout_secs: u64,
    progress: &mut dyn FnMut(u64, u64) -> bool,
) -> Result<u64, String> {
    if let Some(parent) = dest.parent() {
        let _ = fs::create_dir_all(parent);
    }
    let agent = build_agent(ua, Some(overall_timeout_secs), 20, 30, 8);
    let resp = agent.get(url).call().map_err(map_ureq_error)?;
    let total = resp
        .header("Content-Length")
        .and_then(|v| v.trim().parse::<u64>().ok())
        .unwrap_or(0);
    let mut reader = resp.into_reader();
    let mut file = File::create(dest).map_err(|e| format!("не создать файл: {}", e))?;
    let mut buf = vec![0u8; 256 * 1024];
    let mut received: u64 = 0;
    loop {
        let n = match reader.read(&mut buf) {
            Ok(n) => n,
            Err(e) => {
                drop(file);
                let _ = fs::remove_file(dest);
                return Err(short_error_text(&e.to_string()));
            }
        };
        if n == 0 {
            break;
        }
        if let Err(e) = file.write_all(&buf[..n]) {
            drop(file);
            let _ = fs::remove_file(dest);
            return Err(format!("ошибка записи: {}", e));
        }
        received += n as u64;
        if !progress(received, total) {
            let _ = file.flush();
            drop(file);
            let _ = fs::remove_file(dest);
            return Err("Скачивание отменено".to_string());
        }
    }
    let _ = file.flush();
    Ok(received)
}
