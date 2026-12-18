//! Яндекс-перевод и нейроозвучка видео: неофициальный API `api.browser.yandex.ru`
//! (тот же, что использует Яндекс Браузер и открытый проект VOT / vot.js).
//! Протокол — protobuf поверх HTTPS с HMAC-SHA256-подписью тела и заголовками Sec-Vtrans-*.

use std::io::Read;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use serde::Deserialize;
use sha2::{Digest, Sha256};

use crate::net;

pub const CANCELLED: &str = "Отменено пользователем";

const HOST: &str = "https://api.browser.yandex.ru";
const HMAC_KEY: &[u8] = b"bt8xH3VOlb4mqf0nqAibnDOoiPlXsisf";
const COMPONENT_VERSION: &str = "26.11.3.960";
const UA: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/154.0.0.0 YaBrowser/26.11.0.0 Safari/537.36";
/// Размер чанка исходного аудио при загрузке в Яндекс (как в конфиге VOT).
pub const MIN_CHUNK_SIZE: usize = 5_295_308;

pub const ST_FAILED: i64 = 0;
pub const ST_FINISHED: i64 = 1;
pub const ST_WAITING: i64 = 2;
pub const ST_LONG_WAITING: i64 = 3;
pub const ST_PART_CONTENT: i64 = 5;
pub const ST_AUDIO_REQUESTED: i64 = 6;
pub const ST_SESSION_REQUIRED: i64 = 7;

#[derive(Clone, Debug)]
struct Session {
    uuid: String,
    secret_key: String,
    created: Instant,
    expires: u64,
}

static SESSION: Mutex<Option<Session>> = Mutex::new(None);

// ------------------------------------------------------------------ crypto

fn hmac_sha256(key: &[u8], data: &[u8]) -> [u8; 32] {
    let mut block = [0u8; 64];
    if key.len() > 64 {
        let h = Sha256::digest(key);
        block[..32].copy_from_slice(&h);
    } else {
        block[..key.len()].copy_from_slice(key);
    }
    let mut ipad = [0u8; 64];
    let mut opad = [0u8; 64];
    for i in 0..64 {
        ipad[i] = block[i] ^ 0x36;
        opad[i] = block[i] ^ 0x5c;
    }
    let mut inner = Sha256::new();
    inner.update(ipad);
    inner.update(data);
    let inner_hash = inner.finalize();
    let mut outer = Sha256::new();
    outer.update(opad);
    outer.update(inner_hash);
    let out = outer.finalize();
    let mut res = [0u8; 32];
    res.copy_from_slice(&out);
    res
}

fn hex_encode(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut s = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        s.push(HEX[(b >> 4) as usize] as char);
        s.push(HEX[(b & 0x0f) as usize] as char);
    }
    s
}

fn sign_body(data: &[u8]) -> String {
    hex_encode(&hmac_sha256(HMAC_KEY, data))
}

// ------------------------------------------------------------------ protobuf

fn pb_varint(out: &mut Vec<u8>, mut n: u64) {
    loop {
        let b = (n & 0x7f) as u8;
        n >>= 7;
        if n != 0 {
            out.push(b | 0x80);
        } else {
            out.push(b);
            break;
        }
    }
}

fn pb_key(out: &mut Vec<u8>, field: u32, wire_type: u32) {
    pb_varint(out, ((field as u64) << 3) | wire_type as u64);
}

fn pb_str(out: &mut Vec<u8>, field: u32, s: &str) {
    if s.is_empty() {
        return;
    }
    pb_key(out, field, 2);
    pb_varint(out, s.len() as u64);
    out.extend_from_slice(s.as_bytes());
}

fn pb_bytes(out: &mut Vec<u8>, field: u32, b: &[u8]) {
    if b.is_empty() {
        return;
    }
    pb_key(out, field, 2);
    pb_varint(out, b.len() as u64);
    out.extend_from_slice(b);
}

fn pb_msg(out: &mut Vec<u8>, field: u32, msg: &[u8]) {
    if msg.is_empty() {
        return;
    }
    pb_key(out, field, 2);
    pb_varint(out, msg.len() as u64);
    out.extend_from_slice(msg);
}

fn pb_bool(out: &mut Vec<u8>, field: u32, v: bool) {
    if v {
        pb_key(out, field, 0);
        out.push(1);
    }
}

fn pb_u64(out: &mut Vec<u8>, field: u32, v: u64) {
    if v != 0 {
        pb_key(out, field, 0);
        pb_varint(out, v);
    }
}

fn pb_double(out: &mut Vec<u8>, field: u32, v: f64) {
    if v != 0.0 {
        pb_key(out, field, 1);
        out.extend_from_slice(&v.to_le_bytes());
    }
}

#[derive(Debug, Clone)]
enum PbVal {
    Varint(u64),
    Fixed64([u8; 8]),
    Bytes(Vec<u8>),
    Fixed32([u8; 4]),
}

impl PbVal {
    fn u64(&self) -> u64 {
        match self {
            PbVal::Varint(v) => *v,
            _ => 0,
        }
    }
    fn f64(&self) -> f64 {
        match self {
            PbVal::Fixed64(b) => f64::from_le_bytes(*b),
            _ => 0.0,
        }
    }
    fn bytes(&self) -> &[u8] {
        match self {
            PbVal::Bytes(b) => b,
            _ => &[],
        }
    }
    fn str(&self) -> String {
        String::from_utf8_lossy(self.bytes()).into_owned()
    }
    fn bool(&self) -> bool {
        self.u64() != 0
    }
}

fn read_varint(data: &[u8], mut i: usize) -> Result<(u64, usize), String> {
    let mut v = 0u64;
    let mut shift = 0u32;
    while i < data.len() {
        let b = data[i];
        i += 1;
        if shift >= 64 {
            return Err("protobuf: varint слишком длинный".to_string());
        }
        v |= ((b & 0x7f) as u64) << shift;
        if b & 0x80 == 0 {
            return Ok((v, i));
        }
        shift += 7;
    }
    Err("protobuf: обрезанный varint".to_string())
}

fn pb_parse(data: &[u8]) -> Result<Vec<(u32, PbVal)>, String> {
    let mut out = Vec::new();
    let mut i = 0usize;
    let n = data.len();
    while i < n {
        let (tag, ni) = read_varint(data, i)?;
        i = ni;
        let field = (tag >> 3) as u32;
        let wt = (tag & 7) as u8;
        match wt {
            0 => {
                let (v, ni) = read_varint(data, i)?;
                i = ni;
                out.push((field, PbVal::Varint(v)));
            }
            1 => {
                if i + 8 > n {
                    return Err("protobuf: обрезано fixed64".to_string());
                }
                let mut b = [0u8; 8];
                b.copy_from_slice(&data[i..i + 8]);
                i += 8;
                out.push((field, PbVal::Fixed64(b)));
            }
            2 => {
                let (len, ni) = read_varint(data, i)?;
                i = ni;
                let len = len as usize;
                if i + len > n {
                    return Err("protobuf: обрезано поле".to_string());
                }
                out.push((field, PbVal::Bytes(data[i..i + len].to_vec())));
                i += len;
            }
            5 => {
                if i + 4 > n {
                    return Err("protobuf: обрезано fixed32".to_string());
                }
                let mut b = [0u8; 4];
                b.copy_from_slice(&data[i..i + 4]);
                i += 4;
                out.push((field, PbVal::Fixed32(b)));
            }
            _ => return Err(format!("protobuf: неизвестный wire type {}", wt)),
        }
    }
    Ok(out)
}

// ------------------------------------------------------------------ http

fn call(
    method: &str,
    path: &str,
    body: &[u8],
    headers: &[(String, String)],
) -> Result<(u16, Vec<u8>), String> {
    let agent = net::build_agent(UA, Some(120), 10, 100, 2);
    let url = format!("{}{}", HOST, path);
    let mut req = if method == "PUT" {
        agent.put(&url)
    } else {
        agent.post(&url)
    };
    req = req
        .set("User-Agent", UA)
        .set("Accept", "application/x-protobuf")
        .set("Content-Type", "application/x-protobuf")
        .set("Accept-Language", "en")
        .set("Pragma", "no-cache")
        .set("Cache-Control", "no-cache");
    for (k, v) in headers {
        req = req.set(k.as_str(), v.as_str());
    }
    match req.send_bytes(body) {
        Ok(resp) => {
            let status = resp.status();
            let mut data = Vec::new();
            resp.into_reader()
                .take(16_000_000)
                .read_to_end(&mut data)
                .map_err(|e| format!("чтение ответа: {}", e))?;
            Ok((status, data))
        }
        Err(ureq::Error::Status(code, resp)) => {
            let mut data = Vec::new();
            let _ = resp.into_reader().take(1_000_000).read_to_end(&mut data);
            Ok((code, data))
        }
        Err(e) => Err(format!("сеть: {}", e)),
    }
}

fn sec_headers(sess: &Session, prefix: &str, path: &str, body: &[u8]) -> Vec<(String, String)> {
    let token = format!("{}:{}:{}", sess.uuid, path, COMPONENT_VERSION);
    let token_sign = sign_body(token.as_bytes());
    vec![
        (format!("{}-Signature", prefix), sign_body(body)),
        (format!("Sec-{}-Sk", prefix), sess.secret_key.clone()),
        (
            format!("Sec-{}-Token", prefix),
            format!("{}:{}", token_sign, token),
        ),
    ]
}

// ------------------------------------------------------------------ session

fn create_session() -> Result<Session, String> {
    let uuid = uuid::Uuid::new_v4().simple().to_string().to_uppercase();
    let mut body = Vec::new();
    pb_str(&mut body, 1, &uuid);
    pb_str(&mut body, 2, "video-translation");
    let headers = vec![("Vtrans-Signature".to_string(), sign_body(&body))];
    let (status, data) = call("POST", "/session/create", &body, &headers)?;
    if status != 200 {
        return Err(format!("HTTP {} при создании сессии", status));
    }
    let mut secret = String::new();
    let mut expires = 0u64;
    for (f, v) in pb_parse(&data)? {
        match f {
            1 => secret = v.str(),
            2 => expires = v.u64(),
            _ => {}
        }
    }
    if secret.is_empty() || expires == 0 {
        return Err("некорректный ответ сессии Яндекса".to_string());
    }
    Ok(Session {
        uuid,
        secret_key: secret,
        created: Instant::now(),
        expires,
    })
}

/// Сбрасывает кэш сессии (например, после загрузки аудио — Яндекс может «залипнуть» на старой).
pub fn reset_session() {
    if let Ok(mut guard) = SESSION.lock() {
        *guard = None;
    }
}

fn get_session() -> Result<Session, String> {
    if let Ok(mut guard) = SESSION.lock() {
        if let Some(s) = guard.as_ref() {
            if s.created.elapsed().as_secs() + 120 < s.expires {
                return Ok(s.clone());
            }
        }
        let s = create_session()?;
        *guard = Some(s.clone());
        return Ok(s);
    }
    create_session()
}

// ------------------------------------------------------------------ translate

#[derive(Clone, Debug, Default)]
pub struct TranslationResponse {
    pub status: i64,
    pub url: Option<String>,
    pub duration: Option<f64>,
    pub remaining_time: Option<i64>,
    pub translation_id: String,
    pub language: Option<String>,
    pub message: Option<String>,
}

fn decode_translation(data: &[u8]) -> Result<TranslationResponse, String> {
    let mut r = TranslationResponse::default();
    for (f, v) in pb_parse(data)? {
        match f {
            1 => r.url = Some(v.str()),
            2 => r.duration = Some(v.f64()),
            4 => r.status = v.u64() as i64,
            5 => r.remaining_time = Some(v.u64() as i64),
            7 => r.translation_id = v.str(),
            8 => r.language = Some(v.str()),
            9 => r.message = Some(v.str()),
            _ => {}
        }
    }
    Ok(r)
}

pub fn translate_video(
    url: &str,
    duration: f64,
    language: &str,
    response_lang: &str,
    title: &str,
    first_request: bool,
) -> Result<TranslationResponse, String> {
    let sess = get_session()?;
    let mut body = Vec::new();
    pb_str(&mut body, 3, url);
    pb_bool(&mut body, 5, first_request);
    pb_double(&mut body, 6, duration);
    pb_bool(&mut body, 7, true);
    pb_str(&mut body, 8, language);
    pb_str(&mut body, 14, response_lang);
    pb_bool(&mut body, 15, true);
    pb_u64(&mut body, 16, 2);
    pb_str(&mut body, 19, title);
    let path = "/video-translation/translate";
    let headers = sec_headers(&sess, "Vtrans", path, &body);
    let (status, data) = call("POST", path, &body, &headers)?;
    if status != 200 {
        let txt = String::from_utf8_lossy(&data);
        let brief: String = txt.chars().filter(|c| !c.is_control()).take(160).collect();
        let brief = brief.trim();
        return Err(format!(
            "HTTP {}{}",
            status,
            if brief.is_empty() {
                String::new()
            } else {
                format!(": {}", brief)
            }
        ));
    }
    decode_translation(&data)
}

// ------------------------------------------------------------------ audio upload

pub fn upload_audio(
    url: &str,
    translation_id: &str,
    data: &[u8],
    mut progress: impl FnMut(usize, usize) -> bool,
) -> Result<(), String> {
    if data.is_empty() {
        return Err("пустой аудиофайл для Яндекса".to_string());
    }
    let sess = get_session()?;
    let file_id = format!("random-web_mse_proxy-{}", uuid::Uuid::new_v4().simple());
    let n_chunks = data.len().div_ceil(MIN_CHUNK_SIZE);
    let path = "/video-translation/audio";
    let mut uploaded = 0usize;
    for (i, chunk) in data.chunks(MIN_CHUNK_SIZE).enumerate() {
        // PartialAudioBufferObject: chunkId (1, 0-based), audioFile (2)
        let mut abuf = Vec::with_capacity(chunk.len() + 16);
        pb_u64(&mut abuf, 1, i as u64);
        pb_bytes(&mut abuf, 2, chunk);
        // ChunkAudioObject: audioBuffer (1), audioPartsLength (2), fileId (3), version=1 (4)
        let mut chunk_obj = Vec::with_capacity(chunk.len() + 96);
        pb_msg(&mut chunk_obj, 1, &abuf);
        pb_u64(&mut chunk_obj, 2, n_chunks as u64);
        pb_str(&mut chunk_obj, 3, &file_id);
        pb_u64(&mut chunk_obj, 4, 1);
        // VideoTranslationAudioRequest: translationId (1), url (2), partialAudioInfo (4)
        let mut body = Vec::with_capacity(chunk.len() + 160);
        pb_str(&mut body, 1, translation_id);
        pb_str(&mut body, 2, url);
        pb_msg(&mut body, 4, &chunk_obj);
        let headers = sec_headers(&sess, "Vtrans", path, &body);
        let (status, _resp) = call("PUT", path, &body, &headers)?;
        if status != 200 {
            return Err(format!(
                "HTTP {} при загрузке аудио (чанк {}/{})",
                status,
                i + 1,
                n_chunks
            ));
        }
        uploaded += chunk.len();
        if !progress(uploaded, data.len()) {
            return Err(CANCELLED.to_string());
        }
    }
    Ok(())
}

// ------------------------------------------------------------------ subtitles

#[derive(Clone, Debug, Default)]
pub struct SubtitleTrack {
    pub language: String,
    pub translated_language: String,
    pub translated_url: String,
}

#[derive(Clone, Debug, Default)]
pub struct SubtitlesResponse {
    pub waiting: bool,
    pub tracks: Vec<SubtitleTrack>,
}

pub fn get_subtitles(url: &str, language: &str) -> Result<SubtitlesResponse, String> {
    let sess = get_session()?;
    let mut body = Vec::new();
    pb_str(&mut body, 1, url);
    pb_str(&mut body, 2, language);
    let path = "/video-subtitles/get-subtitles";
    let headers = sec_headers(&sess, "Vsubs", path, &body);
    let (status, data) = call("POST", path, &body, &headers)?;
    if status != 200 {
        return Err(format!("HTTP {}", status));
    }
    let mut res = SubtitlesResponse::default();
    for (f, v) in pb_parse(&data)? {
        match f {
            1 => res.waiting = v.bool(),
            2 => {
                let mut t = SubtitleTrack::default();
                for (ff, vv) in pb_parse(v.bytes())? {
                    match ff {
                        1 => t.language = vv.str(),
                        4 => t.translated_language = vv.str(),
                        5 => t.translated_url = vv.str(),
                        _ => {}
                    }
                }
                res.tracks.push(t);
            }
            _ => {}
        }
    }
    Ok(res)
}

pub fn fetch_text(url: &str, timeout_secs: u64) -> Result<String, String> {
    let agent = net::build_agent(UA, Some(timeout_secs), 10, timeout_secs.min(60), 3);
    let resp = agent.get(url).call().map_err(|e| match e {
        ureq::Error::Status(code, _) => format!("HTTP {}", code),
        other => format!("сеть: {}", other),
    })?;
    let mut s = String::new();
    resp.into_reader()
        .take(8_000_000)
        .read_to_string(&mut s)
        .map_err(|e| e.to_string())?;
    Ok(s)
}

#[derive(Deserialize)]
struct SubsRoot {
    subtitles: Vec<SubsItem>,
}

#[derive(Deserialize)]
struct SubsItem {
    #[serde(default)]
    text: String,
    #[serde(rename = "startMs", default)]
    start_ms: f64,
    #[serde(rename = "durationMs", default)]
    duration_ms: f64,
}

fn srt_time(ms: f64) -> String {
    let total = (ms.max(0.0)).round() as u64;
    let ms_part = total % 1000;
    let total_s = total / 1000;
    let s = total_s % 60;
    let m = (total_s / 60) % 60;
    let h = total_s / 3600;
    format!("{:02}:{:02}:{:02},{:03}", h, m, s, ms_part)
}

/// JSON субтитров Яндекса (`{"subtitles":[{"text","startMs","durationMs"}]}`) → SRT.
pub fn subtitles_json_to_srt(json: &str) -> Result<String, String> {
    let root: SubsRoot =
        serde_json::from_str(json).map_err(|e| format!("JSON субтитров: {}", e))?;
    let mut out = String::new();
    let mut idx = 0usize;
    for item in root.subtitles {
        let text = item.text.trim();
        if text.is_empty() {
            continue;
        }
        idx += 1;
        let start = item.start_ms.max(0.0);
        let end = (item.start_ms + item.duration_ms.max(200.0)).max(start + 200.0);
        out.push_str(&format!(
            "{}\n{} --> {}\n{}\n\n",
            idx,
            srt_time(start),
            srt_time(end),
            text
        ));
    }
    Ok(out)
}

/// Небольшая пауза с проверкой отмены (сек).
pub fn sleep_cancellable(secs: f64, cancel: &dyn Fn() -> bool) -> bool {
    let end = Instant::now() + Duration::from_secs_f64(secs.max(0.05));
    while Instant::now() < end {
        if cancel() {
            return false;
        }
        std::thread::sleep(Duration::from_millis(150));
    }
    !cancel()
}
