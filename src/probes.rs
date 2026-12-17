//! Проверки доступности: базовый интернет и целевые HTTPS-ресурсы.

use std::io::Read;
use std::net::{SocketAddr, TcpStream, ToSocketAddrs};
use std::path::Path;
use std::sync::mpsc;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use regex::Regex;

use crate::youtube;

pub const USER_AGENT: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 \
(KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36";
pub const VIDEO_CDN_TAG: &str = "YTCDN:";
pub const VIDEO_DATA_TAG: &str = "YTDATA:";
pub const VIDEO_TAGS: [&str; 2] = [VIDEO_CDN_TAG, VIDEO_DATA_TAG];

pub fn short_error_text(text: &str) -> String {
    let t = text.replace('\n', " ").trim().to_string();
    t.chars().take(160).collect()
}

pub fn http_agent(timeout: f32) -> ureq::Agent {
    static TLS: OnceLock<Arc<native_tls::TlsConnector>> = OnceLock::new();
    let tls = TLS
        .get_or_init(|| {
            Arc::new(
                native_tls::TlsConnector::builder()
                    .build()
                    .unwrap_or_else(|_| native_tls::TlsConnector::new().expect("TLS-коннектор")),
            )
        })
        .clone();
    let dur = Duration::from_secs_f32(timeout.max(0.5));
    ureq::AgentBuilder::new()
        .tls_connector(tls)
        .try_proxy_from_env(false)
        .timeout(dur)
        .timeout_connect(dur)
        .timeout_read(dur)
        .timeout_write(dur)
        .redirects(5)
        .user_agent(USER_AGENT)
        .build()
}

#[derive(Clone, Debug)]
pub struct ProbeSpec {
    pub name: String,
    pub url: String,
    pub group: String,
    pub critical: bool,
}

#[derive(Clone, Debug)]
pub struct ProbeResult {
    pub name: String,
    pub url: String,
    pub group: String,
    pub critical: bool,
    pub ok: bool,
    pub ms: Option<i64>,
    pub status: Option<u16>,
    pub error: String,
}

impl ProbeResult {
    fn fail_from_spec(spec: &ProbeSpec, error: String) -> Self {
        Self {
            name: spec.name.clone(),
            url: spec.url.clone(),
            group: spec.group.clone(),
            critical: spec.critical,
            ok: false,
            ms: None,
            status: None,
            error,
        }
    }
}

#[derive(Clone, Debug)]
pub struct Report {
    pub results: Vec<ProbeResult>,
    pub base_ok: bool,
}

impl Report {
    pub fn total(&self) -> usize {
        self.results.len()
    }

    pub fn succeeded(&self) -> usize {
        self.results.iter().filter(|r| r.ok).count()
    }

    pub fn success_rate(&self) -> f64 {
        if self.total() == 0 {
            0.0
        } else {
            self.succeeded() as f64 / self.total() as f64
        }
    }

    pub fn avg_ms(&self) -> Option<i64> {
        let values: Vec<i64> = self
            .results
            .iter()
            .filter(|r| r.ok)
            .filter_map(|r| r.ms)
            .collect();
        if values.is_empty() {
            None
        } else {
            Some(values.iter().sum::<i64>() / values.len() as i64)
        }
    }

    pub fn critical_ok(&self) -> bool {
        let critical: Vec<&ProbeResult> = self.results.iter().filter(|r| r.critical).collect();
        !critical.is_empty() && critical.iter().all(|r| r.ok)
    }

    pub fn score(&self) -> i64 {
        let avg = self.avg_ms().unwrap_or(0).min(3000);
        let raw = self.success_rate() * 1000.0 - avg as f64 * 0.25;
        raw.round().max(0.0) as i64
    }

    pub fn ok(&self, min_rate: f32) -> bool {
        self.critical_ok() && self.success_rate() >= min_rate as f64
    }

    pub fn failures(&self) -> Vec<&ProbeResult> {
        self.results.iter().filter(|r| !r.ok).collect()
    }

    pub fn missing_services(&self) -> Vec<String> {
        let mut missing: Vec<String> = Vec::new();
        for (group, label) in [
            ("telegram", "Telegram"),
            ("whatsapp", "WhatsApp"),
            ("instagram", "Instagram"),
        ] {
            let items: Vec<&ProbeResult> =
                self.results.iter().filter(|r| r.group == group).collect();
            if !items.is_empty() && !items.iter().any(|r| r.ok) {
                missing.push(label.to_string());
            }
        }
        missing
    }

    pub fn summary(&self) -> String {
        let rate = (self.success_rate() * 100.0).round() as i64;
        let avg = match self.avg_ms() {
            Some(ms) => format!(", {} мс", ms),
            None => String::new(),
        };
        format!("{}% ({}/{}){}", rate, self.succeeded(), self.total(), avg)
    }
}

fn spec(name: &str, url: &str, group: &str, critical: bool) -> ProbeSpec {
    ProbeSpec {
        name: name.to_string(),
        url: url.to_string(),
        group: group.to_string(),
        critical,
    }
}

fn default_probes() -> Vec<ProbeSpec> {
    vec![
        spec("Discord API", "https://discord.com/api/v10/gateway", "discord", true),
        spec("Discord Gateway", "https://gateway.discord.gg", "discord", false),
        spec("Discord CDN", "https://cdn.discordapp.com", "discord", false),
        spec("YouTube", "https://www.youtube.com", "youtube", true),
        spec("YouTube Images", "https://i.ytimg.com", "youtube", true),
        spec("YouTube Video CDN", VIDEO_CDN_TAG, "youtube", true),
        spec("YouTube Video Data", VIDEO_DATA_TAG, "youtube", true),
        spec("YouTube Short", "https://youtu.be", "youtube", false),
    ]
}

fn extra_probes() -> Vec<ProbeSpec> {
    vec![
        spec("Telegram Web", "https://web.telegram.org", "telegram", false),
        spec("Telegram API", "https://api.telegram.org", "telegram", false),
        spec("WhatsApp Web", "https://web.whatsapp.com", "whatsapp", false),
        spec("WhatsApp Media", "https://mmg.whatsapp.net/", "whatsapp", false),
        spec("WhatsApp Static", "https://static.whatsapp.net/", "whatsapp", false),
        spec("Instagram", "https://www.instagram.com", "instagram", false),
        spec("Instagram CDN", "https://scontent.cdninstagram.com", "instagram", false),
    ]
}

/// Читает utils/targets.txt: Key = "https://..." или Key = "PING:1.2.3.4".
pub fn parse_targets(root: &Path) -> Vec<ProbeSpec> {
    let mut specs: Vec<ProbeSpec> = Vec::new();
    let path = root.join("utils").join("targets.txt");
    let Ok(data) = std::fs::read(&path) else {
        return specs;
    };
    let text = String::from_utf8_lossy(&data);
    let Ok(re) = Regex::new(r#"^\s*([A-Za-z0-9_]+)\s*=\s*"([^"]+)""#) else {
        return specs;
    };
    for line in text.lines() {
        let Some(caps) = re.captures(line) else {
            continue;
        };
        let name = caps[1].to_string();
        let value = caps[2].trim();
        if value.to_uppercase().starts_with("PING:") {
            let host = value.split_once(':').map(|(_, h)| h.trim()).unwrap_or("");
            if !host.is_empty() {
                specs.push(spec(&name, &format!("PING:{}", host), "ping", false));
            }
        } else if value.to_lowercase().starts_with("http://")
            || value.to_lowercase().starts_with("https://")
        {
            specs.push(spec(&name, value, "target", false));
        }
    }
    specs
}

pub fn build_probe_list(root: Option<&Path>, include_extra: bool) -> Vec<ProbeSpec> {
    let mut specs = default_probes();
    if include_extra {
        specs.extend(extra_probes());
    }
    if let Some(root) = root {
        let mut seen: Vec<String> = specs
            .iter()
            .map(|s| s.url.trim_end_matches('/').to_lowercase())
            .collect();
        for extra in parse_targets(root) {
            let key = extra.url.trim_end_matches('/').to_lowercase();
            if seen.contains(&key) {
                continue;
            }
            seen.push(key);
            specs.push(extra);
        }
    }
    specs
}

// ------------------------------------------------------------------ probing

fn http_probe(spec: &ProbeSpec, timeout: f32) -> ProbeResult {
    let agent = http_agent(timeout);
    let started = Instant::now();
    let result = agent
        .get(&spec.url)
        .set("Accept", "*/*")
        .set("Accept-Language", "en-US,en;q=0.9")
        .set("Cache-Control", "no-cache")
        .set("Connection", "close")
        .call();
    let ms = started.elapsed().as_millis() as i64;
    match result {
        Ok(resp) => {
            let status = resp.status();
            let mut reader = resp.into_reader();
            let mut buf = [0u8; 256];
            let _ = reader.read(&mut buf);
            ProbeResult {
                name: spec.name.clone(),
                url: spec.url.clone(),
                group: spec.group.clone(),
                critical: spec.critical,
                ok: status < 500,
                ms: Some(ms),
                status: Some(status),
                error: String::new(),
            }
        }
        Err(ureq::Error::Status(code, _resp)) => ProbeResult {
            name: spec.name.clone(),
            url: spec.url.clone(),
            group: spec.group.clone(),
            critical: spec.critical,
            ok: code < 500,
            ms: Some(ms),
            status: Some(code),
            error: format!("HTTP {}", code),
        },
        Err(ureq::Error::Transport(t)) => ProbeResult {
            name: spec.name.clone(),
            url: spec.url.clone(),
            group: spec.group.clone(),
            critical: spec.critical,
            ok: false,
            ms: Some(ms),
            status: None,
            error: short_error_text(&t.to_string()),
        },
    }
}

fn tcp_probe(name: &str, host: &str, timeout: f32) -> ProbeResult {
    let mut last_error = String::new();
    let started = Instant::now();
    let to = Duration::from_secs_f32(timeout.max(0.5));
    for port in [443u16, 80, 53] {
        let addrs: Vec<SocketAddr> = match (host, port).to_socket_addrs() {
            Ok(it) => it.collect(),
            Err(e) => {
                last_error = short_error_text(&e.to_string());
                continue;
            }
        };
        let mut connected = false;
        for addr in addrs {
            match TcpStream::connect_timeout(&addr, to) {
                Ok(_) => {
                    connected = true;
                    break;
                }
                Err(e) => last_error = short_error_text(&e.to_string()),
            }
        }
        if connected {
            return ProbeResult {
                name: name.to_string(),
                url: format!("tcp://{}:{}", host, port),
                group: "ping".to_string(),
                critical: false,
                ok: true,
                ms: Some(started.elapsed().as_millis() as i64),
                status: None,
                error: String::new(),
            };
        }
    }
    ProbeResult {
        name: name.to_string(),
        url: format!("tcp://{}", host),
        group: "ping".to_string(),
        critical: false,
        ok: false,
        ms: None,
        status: None,
        error: last_error,
    }
}

/// Проверка TLS-рукопожатия до хоста googlevideo (именно её режет провайдер).
fn video_cdn_probe(timeout: f32) -> ProbeResult {
    let started = Instant::now();
    let host = youtube::ensure_info(timeout.max(6.0))
        .map(|i| i.cdn_host)
        .unwrap_or_default();
    if host.is_empty() {
        let reason = youtube::last_error();
        return ProbeResult {
            name: "YouTube Video CDN".to_string(),
            url: VIDEO_CDN_TAG.to_string(),
            group: "youtube".to_string(),
            critical: true,
            ok: true,
            ms: None,
            status: None,
            error: format!(
                "CDN не определён ({}) — проверка пропущена",
                if reason.is_empty() {
                    "неизвестная ошибка".to_string()
                } else {
                    reason
                }
            ),
        };
    }
    let mut last_error = String::new();
    for attempt in 0..2 {
        let (ok, error) = tls_handshake(&host, timeout);
        if ok {
            return ProbeResult {
                name: "YouTube Video CDN".to_string(),
                url: format!("https://{}/", host),
                group: "youtube".to_string(),
                critical: true,
                ok: true,
                ms: Some(started.elapsed().as_millis() as i64),
                status: None,
                error: String::new(),
            };
        }
        last_error = error;
        if attempt == 0 {
            std::thread::sleep(Duration::from_millis(400));
        }
    }
    ProbeResult {
        name: "YouTube Video CDN".to_string(),
        url: format!("https://{}/", host),
        group: "youtube".to_string(),
        critical: true,
        ok: false,
        ms: Some(started.elapsed().as_millis() as i64),
        status: None,
        error: if last_error.is_empty() {
            "неизвестная ошибка".to_string()
        } else {
            last_error
        },
    }
}

fn tls_handshake(host: &str, timeout: f32) -> (bool, String) {
    let addrs: Vec<SocketAddr> = match (host, 443u16).to_socket_addrs() {
        Ok(it) => it.collect(),
        Err(e) => return (false, short_error_text(&e.to_string())),
    };
    let connector = match native_tls::TlsConnector::builder().build() {
        Ok(c) => c,
        Err(e) => return (false, short_error_text(&e.to_string())),
    };
    let to = Duration::from_secs_f32(timeout.max(0.5));
    let mut last = String::new();
    for addr in addrs {
        let stream = match TcpStream::connect_timeout(&addr, to) {
            Ok(s) => s,
            Err(e) => {
                last = short_error_text(&e.to_string());
                continue;
            }
        };
        let _ = stream.set_read_timeout(Some(to));
        let _ = stream.set_write_timeout(Some(to));
        match connector.connect(host, stream) {
            Ok(_tls) => return (true, String::new()),
            Err(e) => last = short_error_text(&e.to_string()),
        }
    }
    (
        false,
        if last.is_empty() {
            "неизвестная ошибка".to_string()
        } else {
            last
        },
    )
}

fn video_data_probe(timeout: f32) -> ProbeResult {
    let (ok, ms, error) = youtube::check_download(timeout);
    ProbeResult {
        name: "YouTube Video Data".to_string(),
        url: VIDEO_DATA_TAG.to_string(),
        group: "youtube".to_string(),
        critical: true,
        ok,
        ms,
        status: None,
        error,
    }
}

fn run_probe(spec: &ProbeSpec, timeout: f32) -> ProbeResult {
    if spec.url == VIDEO_CDN_TAG {
        return video_cdn_probe(timeout);
    }
    if spec.url == VIDEO_DATA_TAG {
        return video_data_probe(timeout);
    }
    if spec.url.to_uppercase().starts_with("PING:") {
        let host = spec.url.split_once(':').map(|(_, h)| h).unwrap_or("");
        return tcp_probe(&spec.name, host, timeout);
    }
    http_probe(spec, timeout)
}

fn run_parallel(specs: &[ProbeSpec], timeout: f32, budget_secs: f32) -> Vec<ProbeResult> {
    let (tx, rx) = mpsc::channel::<(usize, ProbeResult)>();
    for (index, spec) in specs.iter().enumerate() {
        let spec = spec.clone();
        let tx = tx.clone();
        std::thread::spawn(move || {
            let result = run_probe(&spec, timeout);
            let _ = tx.send((index, result));
        });
    }
    // tx исходный нужно отпустить, чтобы rx завершился при потере всех потоков
    drop(tx);
    let deadline = Instant::now() + Duration::from_secs_f32(budget_secs);
    let mut results: Vec<Option<ProbeResult>> = vec![None; specs.len()];
    let mut received = 0usize;
    while received < specs.len() {
        let now = Instant::now();
        if now >= deadline {
            break;
        }
        match rx.recv_timeout(deadline - now) {
            Ok((index, result)) => {
                results[index] = Some(result);
                received += 1;
            }
            Err(_) => break,
        }
    }
    specs
        .iter()
        .enumerate()
        .map(|(i, spec)| {
            results[i]
                .take()
                .unwrap_or_else(|| ProbeResult::fail_from_spec(spec, "таймаут".to_string()))
        })
        .collect()
}

/// Проверяет цели. full=false — только критичные (Discord API + YouTube).
pub fn check_targets(root: Option<&Path>, timeout: f32, full: bool, include_extra: bool) -> Report {
    let mut specs = build_probe_list(root, include_extra);
    if !full {
        specs.retain(|s| s.critical && !VIDEO_TAGS.contains(&s.url.as_str()));
    }
    if specs.is_empty() {
        return Report {
            results: Vec::new(),
            base_ok: false,
        };
    }
    if full {
        // Получаем URL видео один раз до параллельных проб (кэшируется на час).
        youtube::ensure_info(timeout.max(6.0));
    }
    // В полном режиме есть проба скачивания видео (до 2 попыток по timeout), даём запас.
    let budget = (timeout * 1.8 + 1.5).max(9.0);
    let mut results = run_parallel(&specs, timeout, budget);

    // Повторяем неудачные пробы (кроме видео): одиночный сетевой сбой не должен
    // «валить» рабочую стратегию.
    let failed: Vec<ProbeSpec> = specs
        .iter()
        .zip(results.iter())
        .filter(|(spec, res)| !res.ok && !VIDEO_TAGS.contains(&spec.url.as_str()))
        .map(|(spec, _)| spec.clone())
        .collect();
    if !failed.is_empty() {
        let retried = run_parallel(&failed, timeout, budget);
        for (spec, res) in failed.iter().zip(retried.into_iter()) {
            if res.ok {
                if let Some(pos) = specs.iter().position(|s| &s.name == &spec.name && s.url == spec.url)
                {
                    results[pos] = res;
                }
            }
        }
    }
    Report {
        results,
        base_ok: true,
    }
}

// --------------------------------------------------------------- base internet

static BASE_CACHE: Mutex<Option<(Instant, bool)>> = Mutex::new(None);

/// Проверка наличия интернета по TCP до публичных DNS (не ICMP).
pub fn base_internet_ok(timeout: f32, cache_seconds: f32) -> bool {
    if let Ok(guard) = BASE_CACHE.lock() {
        if let Some((at, value)) = *guard {
            if at.elapsed().as_secs_f32() < cache_seconds {
                return value;
            }
        }
    }
    let endpoints: [(&str, u16); 6] = [
        ("1.1.1.1", 443),
        ("8.8.8.8", 443),
        ("77.88.8.8", 443),
        ("9.9.9.9", 443),
        ("8.8.8.8", 53),
        ("ya.ru", 443),
    ];
    let (tx, rx) = mpsc::channel::<bool>();
    for (host, port) in endpoints {
        let tx = tx.clone();
        let host = host.to_string();
        let to = Duration::from_secs_f32(timeout.max(0.5));
        std::thread::spawn(move || {
            let addrs: Vec<SocketAddr> = match (host.as_str(), port).to_socket_addrs() {
                Ok(it) => it.collect(),
                Err(_) => return,
            };
            for addr in addrs {
                if TcpStream::connect_timeout(&addr, to).is_ok() {
                    let _ = tx.send(true);
                    return;
                }
            }
        });
    }
    drop(tx);
    let deadline = Instant::now() + Duration::from_secs_f32(timeout + 0.5);
    let mut value = false;
    loop {
        let now = Instant::now();
        if now >= deadline {
            break;
        }
        match rx.recv_timeout(deadline - now) {
            Ok(true) => {
                value = true;
                break;
            }
            Ok(false) => continue,
            Err(_) => break,
        }
    }
    if let Ok(mut guard) = BASE_CACHE.lock() {
        *guard = Some((Instant::now(), value));
    }
    value
}
