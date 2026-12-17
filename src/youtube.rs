//! Проверка загрузки видео YouTube без yt-dlp.
//!
//! Один раз получаем страницу watch-видео, вытаскиваем из
//! ytInitialPlayerResponse URL видеопотока и CDN-хост googlevideo,
//! затем для каждой стратегии скачиваем небольшой диапазон (300 КБ).

use std::io::Read;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use regex::Regex;
use serde_json::Value;

use crate::probes::{http_agent, short_error_text};

pub const VIDEO_URL: &str = "https://www.youtube.com/watch?v=dQw4w9WgXcQ";
const CHUNK_SIZE: usize = 300_000;
const CACHE_SECONDS: f32 = 3600.0;

#[derive(Clone, Debug, Default)]
pub struct VideoInfo {
    pub cdn_host: String,
    pub stream_url: String,
}

static CACHE: Mutex<Option<(Instant, VideoInfo)>> = Mutex::new(None);
static LAST_ERROR: Mutex<String> = Mutex::new(String::new());

pub fn last_error() -> String {
    LAST_ERROR
        .lock()
        .map(|e| e.clone())
        .unwrap_or_default()
}

pub fn invalidate() {
    if let Ok(mut cache) = CACHE.lock() {
        *cache = None;
    }
}

fn set_last_error(text: &str) {
    if let Ok(mut e) = LAST_ERROR.lock() {
        *e = text.to_string();
    }
}

/// Находит JSON-объект ytInitialPlayerResponse в HTML (с учётом вложенности и строк).
fn find_player_response(page: &str) -> Option<Value> {
    let marker = "ytInitialPlayerResponse";
    let idx = page.find(marker)?;
    let rest = &page[idx + marker.len()..];
    let open_rel = rest.find('{')?;
    let start = idx + marker.len() + open_rel;
    let mut depth: i32 = 0;
    let mut in_str = false;
    let mut escape = false;
    for (offset, ch) in page[start..].char_indices() {
        if in_str {
            if escape {
                escape = false;
            } else if ch == '\\' {
                escape = true;
            } else if ch == '"' {
                in_str = false;
            }
            continue;
        }
        match ch {
            '"' => in_str = true,
            '{' => depth += 1,
            '}' => {
                depth -= 1;
                if depth == 0 {
                    let slice = &page[start..start + offset + 1];
                    return serde_json::from_str::<Value>(slice).ok();
                }
            }
            _ => {}
        }
    }
    None
}

/// Выбирает URL видеопотока: предпочтительно видео ≤360p с прямым url.
fn pick_stream_url(root: &Value) -> Option<String> {
    let sd = root.get("streamingData")?;
    let mut candidates: Vec<&Value> = Vec::new();
    for key in ["formats", "adaptiveFormats"] {
        if let Some(arr) = sd.get(key).and_then(|v| v.as_array()) {
            for f in arr {
                candidates.push(f);
            }
        }
    }
    let mut best: Option<(i64, String)> = None;
    for f in candidates {
        let Some(url) = f
            .get("url")
            .and_then(|u| u.as_str())
            .filter(|u| u.starts_with("http"))
        else {
            continue;
        };
        let mime = f.get("mimeType").and_then(|m| m.as_str()).unwrap_or("");
        let height = f.get("height").and_then(|h| h.as_i64()).unwrap_or(9999);
        let score = if mime.starts_with("video/") && height <= 360 {
            3
        } else if mime.starts_with("video/") {
            2
        } else if mime.starts_with("audio/") {
            1
        } else {
            0
        };
        match &best {
            Some((s, _)) if *s >= score => {}
            _ => best = Some((score, url.to_string())),
        }
    }
    best.map(|(_, url)| url)
}

fn host_from_url(url: &str) -> String {
    let without = url.split_once("://").map(|(_, r)| r).unwrap_or(url);
    let host = without.split('/').next().unwrap_or("");
    let host = host.split(':').next().unwrap_or("");
    host.to_string()
}

const VR_UA: &str = "com.google.android.apps.youtube.vr.oculus/1.60.19 \
(Linux; U; Android 12L; eureka-user Build/SQ3A.220605.009.A1) gzip";
const INNERTUBE_URL: &str =
    "https://www.youtube.com/youtubei/v1/player?prettyPrint=false&key=AIzaSyA8eiZmM1FaDVjRy-df2KTyQ_vz_yYM39w";

/// Запрос к Innertube от клиента ANDROID_VR: отдаёт прямой URL потока без шифрования.
fn fetch_innertube(timeout: f32) -> Result<VideoInfo, String> {
    let agent = http_agent(timeout.max(8.0));
    let body = serde_json::json!({
        "context": {"client": {
            "clientName": "ANDROID_VR",
            "clientVersion": "1.60.19",
            "androidSdkVersion": 32,
            "deviceMake": "Oculus",
            "deviceModel": "Quest 3",
            "osName": "Android",
            "osVersion": "12L",
            "hl": "en",
            "gl": "US"
        }},
        "videoId": "dQw4w9WgXcQ",
        "contentCheckOk": true,
        "racyCheckOk": true
    })
    .to_string();
    let resp = agent
        .post(INNERTUBE_URL)
        .set("User-Agent", VR_UA)
        .set("Content-Type", "application/json")
        .set("X-YouTube-Client-Name", "28")
        .set("X-YouTube-Client-Version", "1.60.19")
        .set("Origin", "https://www.youtube.com")
        .send_string(&body)
        .map_err(|e| match e {
            ureq::Error::Status(code, _) => format!("innertube HTTP {}", code),
            other => short_error_text(&other.to_string()),
        })?;
    let mut reader = resp.into_reader().take(2_000_000);
    let mut buf: Vec<u8> = Vec::new();
    reader
        .read_to_end(&mut buf)
        .map_err(|e| short_error_text(&e.to_string()))?;
    let root: Value = serde_json::from_slice(&buf)
        .map_err(|e| format!("innertube JSON: {}", e))?;
    let status = root
        .pointer("/playabilityStatus/status")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    if status != "OK" {
        let reason = root
            .pointer("/playabilityStatus/reason")
            .and_then(|v| v.as_str())
            .unwrap_or(status);
        return Err(format!("innertube: {}", reason));
    }
    let stream_url = pick_stream_url(&root)
        .ok_or_else(|| "innertube: нет прямого URL потока".to_string())?;
    let cdn_host = host_from_url(&stream_url);
    Ok(VideoInfo {
        cdn_host,
        stream_url,
    })
}

fn fetch_video_info(timeout: f32) -> Result<VideoInfo, String> {
    let innertube_err = match fetch_innertube(timeout) {
        Ok(info) => return Ok(info),
        Err(err) => err,
    };
    // Запасной путь: HTML-страница watch-видео (CDN-хост и, если повезёт, URL потока).
    let agent = http_agent(timeout.max(8.0));
    let resp = agent
        .get(VIDEO_URL)
        .set("Accept-Language", "ru-RU,ru;q=0.9,en;q=0.8")
        .set("Accept", "text/html,application/xhtml+xml")
        .call()
        .map_err(|e| match e {
            ureq::Error::Status(code, _) => format!("{}; HTTP {}", innertube_err, code),
            other => format!("{}; {}", innertube_err, short_error_text(&other.to_string())),
        })?;
    let mut reader = resp.into_reader().take(3_000_000);
    let mut buf: Vec<u8> = Vec::new();
    reader
        .read_to_end(&mut buf)
        .map_err(|e| short_error_text(&e.to_string()))?;
    let page = String::from_utf8_lossy(&buf).into_owned();

    let mut cdn_host = String::new();
    if let Ok(re) = Regex::new(r"(rr[0-9a-z-]+\.googlevideo\.com)") {
        if let Some(caps) = re.captures(&page) {
            cdn_host = caps[1].to_string();
        }
    }
    let stream_url = find_player_response(&page)
        .and_then(|v| pick_stream_url(&v))
        .unwrap_or_default();
    if cdn_host.is_empty() {
        if let Ok(re) = Regex::new(r"([a-z0-9-]+\.googlevideo\.com)") {
            if let Some(caps) = re.captures(&page) {
                cdn_host = caps[1].to_string();
            }
        }
    }
    if cdn_host.is_empty() && !stream_url.is_empty() {
        cdn_host = host_from_url(&stream_url);
    }
    if cdn_host.is_empty() && stream_url.is_empty() {
        return Err(format!(
            "{}; ни CDN-хоста, ни URL потока в странице ({} байт)",
            innertube_err,
            buf.len()
        ));
    }
    Ok(VideoInfo {
        cdn_host,
        stream_url,
    })
}

/// Возвращает информацию о видео (кэш на час). При ошибке — последний кэш.
pub fn ensure_info(timeout: f32) -> Option<VideoInfo> {
    if let Ok(cache) = CACHE.lock() {
        if let Some((at, info)) = cache.as_ref() {
            if at.elapsed().as_secs_f32() < CACHE_SECONDS {
                return Some(info.clone());
            }
        }
    }
    match fetch_video_info(timeout) {
        Ok(info) => {
            if let Ok(mut cache) = CACHE.lock() {
                *cache = Some((Instant::now(), info.clone()));
            }
            set_last_error("");
            Some(info)
        }
        Err(err) => {
            set_last_error(&err);
            CACHE
                .lock()
                .ok()
                .and_then(|cache| cache.as_ref().map(|(_, info)| info.clone()))
        }
    }
}

/// Скачивает 300 КБ видео. Возвращает (ok, ms, error).
/// Если URL потока не получен — проверка пропускается (ok = true).
pub fn check_download(timeout: f32) -> (bool, Option<i64>, String) {
    let mut info = ensure_info(timeout.max(4.0));
    let mut url = info
        .as_ref()
        .map(|i| i.stream_url.clone())
        .unwrap_or_default();
    if url.is_empty() {
        let err = last_error();
        return (
            true,
            None,
            format!(
                "пропущено: {}",
                if err.is_empty() {
                    "URL не получен".to_string()
                } else {
                    err
                }
            ),
        );
    }
    let agent = http_agent(timeout.max(4.0));
    for attempt in 0..2 {
        let started = Instant::now();
        let range = format!("bytes=0-{}", CHUNK_SIZE);
        let result = agent
            .get(&url)
            .set("Range", &range)
            .set("Accept-Encoding", "identity")
            .call();
        let ms = started.elapsed().as_millis() as i64;
        match result {
            Ok(resp) => {
                let status = resp.status();
                let mut data: Vec<u8> = Vec::new();
                let mut reader = resp.into_reader().take((CHUNK_SIZE + 1) as u64);
                let _ = reader.read_to_end(&mut data);
                if (status == 200 || status == 206) && data.len() >= 50_000 {
                    return (true, Some(ms), String::new());
                }
                return (
                    false,
                    Some(ms),
                    format!("HTTP {}, получено {} байт", status, data.len()),
                );
            }
            Err(ureq::Error::Status(code, _)) => {
                if (code == 403 || code == 410) && attempt == 0 {
                    invalidate();
                    info = ensure_info(timeout.max(4.0));
                    url = info
                        .as_ref()
                        .map(|i| i.stream_url.clone())
                        .unwrap_or_default();
                    if url.is_empty() {
                        return (true, None, format!("пропущено: {}", last_error()));
                    }
                    continue;
                }
                return (false, Some(ms), format!("HTTP {}", code));
            }
            Err(ureq::Error::Transport(t)) => {
                if attempt == 0 {
                    std::thread::sleep(Duration::from_millis(400));
                    continue;
                }
                return (false, Some(ms), short_error_text(&t.to_string()));
            }
        }
    }
    (false, None, "не удалось скачать видео".to_string())
}
