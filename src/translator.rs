//! Перевод YouTube-видео на русский: yt-dlp + ffmpeg + whisper.cpp + Google Translate + edge-tts
//! (с резервным Google Translate TTS, если edge-tts недоступен).
//! Результат: MP4 с двумя аудиодорожками (оригинал + русская озвучка), SRT (русские и оригинальные),
//! опционально отдельный файл с заменённой дорожкой (дубляж).

use std::fs::{self, File};
use std::io::{BufWriter, Read, Seek, SeekFrom, Write};
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use regex::Regex;
use serde::Deserialize;

use crate::net;
use crate::paths;
use crate::tts;
use crate::util;
use crate::yandex;

const CREATE_NO_WINDOW: u32 = 0x0800_0000;
const UA_BROWSER: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36";
const YTDLP_URL: &str = "https://github.com/yt-dlp/yt-dlp/releases/latest/download/yt-dlp.exe";
const FFMPEG_URL: &str = "https://www.gyan.dev/ffmpeg/builds/ffmpeg-release-essentials.zip";
const WHISPER_ASSET: &str = "whisper-blas-bin-x64.zip";
const WHISPER_FALLBACK_URL: &str = "https://github.com/ggml-org/whisper.cpp/releases/download/b5907/whisper-blas-bin-x64.zip";
/// Зеркало официальных моделей ggml-org/whisper.cpp в релизе нашего GitHub (доступно из РФ,
/// когда huggingface.co и hf-mirror.com блокируются провайдером).
const MODEL_RELEASE_BASE: &str =
    "https://github.com/mazitov5atbip-source/zapret-manager-rs/releases/download/models-v1/";
const HF_MODEL_BASE: &str = "https://huggingface.co/ggerganov/whisper.cpp/resolve/main/";
const HF_MIRROR_BASE: &str = "https://hf-mirror.com/ggerganov/whisper.cpp/resolve/main/";
pub const CANCELLED: &str = "Отменено пользователем";

#[derive(Clone, Debug)]
pub struct TranslateOptions {
    /// Движок: "yandex" (нейроозвучка Яндекса, быстро) или "whisper" (Whisper + Google, запасной).
    pub engine: String,
    /// "turbo" (качество, ~548 МБ) или "small" (быстрее, ~466 МБ) — только для whisper.
    pub model: String,
    pub voice: String,
    pub dub_file: bool,
}

impl Default for TranslateOptions {
    fn default() -> Self {
        Self {
            engine: "yandex".to_string(),
            model: "turbo".to_string(),
            voice: tts::DEFAULT_VOICE.to_string(),
            dub_file: false,
        }
    }
}

impl TranslateOptions {
    pub fn model_file(&self) -> &'static str {
        if self.model == "small" {
            "ggml-small.bin"
        } else {
            "ggml-large-v3-turbo-q5_0.bin"
        }
    }
}

#[derive(Clone, Debug)]
pub struct TranslateResult {
    pub dir: String,
    pub video: String,
    pub srt_ru: String,
    pub srt_orig: String,
    pub dub: Option<String>,
}

impl TranslateResult {
    pub fn from_video(video: &Path) -> Self {
        let dir = video
            .parent()
            .map(|p| p.display().to_string())
            .unwrap_or_default();
        let stem = video
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("video");
        let srt_ru = video.with_file_name(format!("{}.ru.srt", stem));
        let srt_orig = video.with_file_name(format!("{}.orig.srt", stem));
        let dub_path = video.with_file_name(format!("{}.dub.mp4", stem));
        Self {
            dir,
            video: video.display().to_string(),
            srt_ru: if srt_ru.is_file() {
                srt_ru.display().to_string()
            } else {
                String::new()
            },
            srt_orig: if srt_orig.is_file() {
                srt_orig.display().to_string()
            } else {
                String::new()
            },
            dub: if dub_path.is_file() {
                Some(dub_path.display().to_string())
            } else {
                None
            },
        }
    }
}

#[derive(Clone, Debug)]
pub struct TranslateProgress {
    pub stage: String,
    pub fraction: Option<f32>,
    pub detail: String,
}

pub enum TransEvent {
    Log(&'static str, String),
    Stage {
        name: &'static str,
        frac: Option<f32>,
        detail: String,
    },
}

// --------------------------------------------------------------------- paths

pub fn tools_dir() -> PathBuf {
    paths::data_dir().join("tools")
}

pub fn yt_dlp_path() -> PathBuf {
    tools_dir().join("yt-dlp.exe")
}

pub fn ffmpeg_path() -> PathBuf {
    tools_dir().join("ffmpeg.exe")
}

pub fn ffprobe_path() -> PathBuf {
    tools_dir().join("ffprobe.exe")
}

pub fn whisper_dir() -> PathBuf {
    tools_dir().join("whisper")
}

pub fn models_dir() -> PathBuf {
    tools_dir().join("models")
}

pub fn whisper_exe() -> Option<PathBuf> {
    util::find_file_recursive(&whisper_dir(), &["whisper-cli.exe"], 5)
        .or_else(|| util::find_file_recursive(&whisper_dir(), &["main.exe"], 5))
}

pub fn model_path(opts: &TranslateOptions) -> PathBuf {
    models_dir().join(opts.model_file())
}

pub fn translations_dir() -> PathBuf {
    let dir = paths::data_dir().join("translations");
    let _ = fs::create_dir_all(&dir);
    dir
}

// ------------------------------------------------------------------- helpers

fn log(emit: &mut dyn FnMut(TransEvent), level: &'static str, msg: impl Into<String>) {
    emit(TransEvent::Log(level, msg.into()));
}

fn stage(
    emit: &mut dyn FnMut(TransEvent),
    name: &'static str,
    frac: Option<f32>,
    detail: impl Into<String>,
) {
    emit(TransEvent::Stage {
        name,
        frac,
        detail: detail.into(),
    });
}

fn tail_text(text: &str, max_chars: usize) -> String {
    let cleaned = text.replace('\r', "");
    let chars: Vec<char> = cleaned.chars().collect();
    if chars.len() <= max_chars {
        cleaned.trim().to_string()
    } else {
        chars[chars.len() - max_chars..]
            .iter()
            .collect::<String>()
            .trim()
            .to_string()
    }
}

fn last_percent(text: &str) -> Option<f32> {
    static RE: OnceLock<Regex> = OnceLock::new();
    let re = RE.get_or_init(|| Regex::new(r"(\d{1,3})(?:\.\d+)?%").unwrap());
    re.captures_iter(text)
        .filter_map(|c| c[1].parse::<f32>().ok())
        .last()
        .map(|v| (v / 100.0).clamp(0.0, 1.0))
}

fn copy_replace(src: &Path, dst: &Path) -> Result<(), String> {
    if dst.exists() {
        let _ = fs::remove_file(dst);
    }
    fs::copy(src, dst)
        .map(|_| ())
        .map_err(|e| format!("Не удалось скопировать {}: {}", dst.display(), e))
}

fn extract_zip_or_err(archive: &Path, dest: &Path) -> Result<(), String> {
    util::zip_extract(archive, dest).map_err(|e| format!("Не удалось распаковать архив: {}", e))
}

/// Запуск консольной программы с выводом в лог-файл; поддерживает отмену, таймаут и чтение хвоста.
fn run_capture(
    program: &Path,
    args: &[String],
    cwd: Option<&Path>,
    timeout_secs: u64,
    cancel: &dyn Fn() -> bool,
    mut on_tail: Option<&mut dyn FnMut(&str)>,
) -> Result<(i32, String), String> {
    let run_dir = util::unique_temp_dir("run");
    let log_path = run_dir.join("out.log");
    let out = File::create(&log_path).map_err(|e| e.to_string())?;
    let err = out.try_clone().map_err(|e| e.to_string())?;
    let mut cmd = Command::new(program);
    cmd.args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::from(out))
        .stderr(Stdio::from(err))
        .creation_flags(CREATE_NO_WINDOW);
    if let Some(cwd) = cwd {
        cmd.current_dir(cwd);
    }
    let mut child = cmd
        .spawn()
        .map_err(|e| format!("Не удалось запустить {}: {}", program.display(), e))?;
    let started = Instant::now();
    let mut offset: u64 = 0;
    let mut tail_buf = String::new();
    let code: i32 = loop {
        match child.try_wait() {
            Ok(Some(st)) => break st.code().unwrap_or(-1),
            Ok(None) => {
                if cancel() {
                    let _ = child.kill();
                    let _ = child.wait();
                    util::remove_dir_quiet(&run_dir);
                    return Err(CANCELLED.to_string());
                }
                if started.elapsed() > Duration::from_secs(timeout_secs) {
                    let _ = child.kill();
                    let _ = child.wait();
                    util::remove_dir_quiet(&run_dir);
                    return Err(format!("{} не завершился вовремя", program.display()));
                }
                if let Some(cb) = on_tail.as_deref_mut() {
                    if let Ok(mut f) = File::open(&log_path) {
                        let len = f.metadata().map(|m| m.len()).unwrap_or(0);
                        if len > offset {
                            let _ = f.seek(SeekFrom::Start(offset));
                            let mut buf = Vec::new();
                            let _ = f.read_to_end(&mut buf);
                            offset = len;
                            let chunk = String::from_utf8_lossy(&buf).into_owned();
                            tail_buf.push_str(&chunk);
                            if tail_buf.len() > 60_000 {
                                let cut = tail_buf.len() - 30_000;
                                let cut = tail_buf
                                    .char_indices()
                                    .find(|(i, _)| *i >= cut)
                                    .map(|(i, _)| i)
                                    .unwrap_or(0);
                                tail_buf.drain(..cut);
                            }
                            // В колбэк отдаём небольшой хвост, чтобы регулярки видели последние проценты.
                            let n = tail_buf.len();
                            let start = if n > 2000 { n - 2000 } else { 0 };
                            let start = tail_buf
                                .char_indices()
                                .find(|(i, _)| *i >= start)
                                .map(|(i, _)| i)
                                .unwrap_or(0);
                            let tail: String = tail_buf[start..].to_string();
                            cb(&tail);
                        }
                    }
                }
                std::thread::sleep(Duration::from_millis(80));
            }
            Err(_) => break -1,
        }
    };
    let text = fs::read(&log_path)
        .map(|d| String::from_utf8_lossy(&d).into_owned())
        .unwrap_or_default();
    util::remove_dir_quiet(&run_dir);
    let _ = code;
    Ok((code, text))
}

fn download_with_progress(
    url: &str,
    dest: &Path,
    timeout_secs: u64,
    stage_name: &'static str,
    label: &str,
    emit: &mut dyn FnMut(TransEvent),
    cancel: &dyn Fn() -> bool,
) -> Result<(), String> {
    let mut last_step: i32 = -1;
    let mut progress = |received: u64, total: u64| -> bool {
        if cancel() {
            return false;
        }
        let frac = if total > 0 {
            Some((received as f32 / total as f32).clamp(0.0, 1.0))
        } else {
            None
        };
        let step = if total > 0 {
            (received as f64 / total as f64 * 20.0) as i32
        } else {
            (received / (4 * 1024 * 1024)) as i32
        };
        if step != last_step {
            last_step = step;
            let detail = if total > 0 {
                format!(
                    "{}: {:.1} / {:.1} МБ",
                    label,
                    received as f64 / 1048576.0,
                    total as f64 / 1048576.0
                )
            } else {
                format!("{}: {:.1} МБ", label, received as f64 / 1048576.0)
            };
            emit(TransEvent::Stage {
                name: stage_name,
                frac,
                detail,
            });
        }
        true
    };
    match net::download_file(url, dest, UA_BROWSER, timeout_secs, &mut progress) {
        Ok(_) => Ok(()),
        Err(e) => {
            if e.contains("тменено") {
                Err(CANCELLED.to_string())
            } else {
                Err(e)
            }
        }
    }
}

fn ffmpeg_github_url() -> Result<String, String> {
    let data = net::fetch_json(
        "https://api.github.com/repositories/292087234/releases/latest",
        "ZapretManagerRS",
    )?;
    let assets = data
        .get("assets")
        .and_then(|v| v.as_array())
        .ok_or("в релизе ffmpeg нет ассетов")?;
    for asset in assets {
        let name = asset.get("name").and_then(|v| v.as_str()).unwrap_or("");
        let lower = name.to_lowercase();
        if lower.contains("win64-gpl") && !lower.contains("shared") && lower.ends_with(".zip") {
            return Ok(asset
                .get("browser_download_url")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string());
        }
    }
    Err("не найден ассет ffmpeg win64-gpl на GitHub".to_string())
}

fn whisper_asset_url() -> Option<String> {
    let data = net::fetch_json(
        "https://api.github.com/repos/ggml-org/whisper.cpp/releases?per_page=10",
        "ZapretManagerRS",
    )
    .ok()?;
    for release in data.as_array()? {
        if let Some(assets) = release.get("assets").and_then(|v| v.as_array()) {
            for asset in assets {
                let name = asset.get("name").and_then(|v| v.as_str()).unwrap_or("");
                if name == WHISPER_ASSET {
                    return Some(
                        asset
                            .get("browser_download_url")
                            .and_then(|v| v.as_str())
                            .unwrap_or("")
                            .to_string(),
                    );
                }
            }
        }
    }
    None
}

/// Скачивает недостающие sidecar-программы: yt-dlp.exe, ffmpeg.exe/ffprobe.exe и (при необходимости) whisper.cpp.
pub fn ensure_sidecars(
    emit: &mut dyn FnMut(TransEvent),
    cancel: &dyn Fn() -> bool,
    need_whisper: bool,
) -> Result<(), String> {
    let tools = tools_dir();
    fs::create_dir_all(&tools).map_err(|e| e.to_string())?;

    // yt-dlp.exe
    let ytdlp = yt_dlp_path();
    let ytdlp_ok = ytdlp.is_file()
        && fs::metadata(&ytdlp).map(|m| m.len() > 500_000).unwrap_or(false)
        && util::file_starts_with(&ytdlp, b"MZ");
    if !ytdlp_ok {
        log(emit, "INFO", "Переводчик: скачивание yt-dlp.exe…");
        let tmp = tools.join("yt-dlp.download");
        download_with_progress(
            YTDLP_URL,
            &tmp,
            900,
            "Скачивание yt-dlp…",
            "yt-dlp",
            emit,
            cancel,
        )?;
        if !util::file_starts_with(&tmp, b"MZ") {
            let _ = fs::remove_file(&tmp);
            return Err("yt-dlp.exe скачался повреждённым".to_string());
        }
        copy_replace(&tmp, &ytdlp)?;
        let _ = fs::remove_file(&tmp);
        log(emit, "INFO", "Переводчик: yt-dlp.exe готов");
    }

    // ffmpeg.exe + ffprobe.exe
    if !ffmpeg_path().is_file() || !ffprobe_path().is_file() {
        log(
            emit,
            "INFO",
            "Переводчик: скачивание ffmpeg (сборка gyan.dev, ~90 МБ)…",
        );
        let zip = tools.join("ffmpeg.download.zip");
        if let Err(e) = download_with_progress(
            FFMPEG_URL,
            &zip,
            1800,
            "Скачивание ffmpeg…",
            "ffmpeg",
            emit,
            cancel,
        ) {
            if e == CANCELLED {
                return Err(e);
            }
            log(
                emit,
                "WARN",
                format!("gyan.dev недоступен ({}), пробую BtbN/FFmpeg-Builds на GitHub…", e),
            );
            let alt = ffmpeg_github_url()?;
            download_with_progress(&alt, &zip, 1800, "Скачивание ffmpeg…", "ffmpeg", emit, cancel)?;
        }
        let tmp = tools.join("_ffmpeg_unpack");
        util::remove_dir_quiet(&tmp);
        extract_zip_or_err(&zip, &tmp)?;
        let ff = util::find_file_recursive(&tmp, &["ffmpeg.exe"], 5)
            .ok_or_else(|| "В архиве ffmpeg не найден ffmpeg.exe".to_string())?;
        let fp = util::find_file_recursive(&tmp, &["ffprobe.exe"], 5)
            .ok_or_else(|| "В архиве ffmpeg не найден ffprobe.exe".to_string())?;
        copy_replace(&ff, &ffmpeg_path())?;
        copy_replace(&fp, &ffprobe_path())?;
        let _ = fs::remove_file(&zip);
        util::remove_dir_quiet(&tmp);
        log(emit, "INFO", "Переводчик: ffmpeg/ffprobe готовы");
    }

    // whisper.cpp (CPU BLAS сборка) — нужен только запасному движку Whisper
    if need_whisper && whisper_exe().is_none() {
        log(
            emit,
            "INFO",
            "Переводчик: скачивание whisper.cpp (Windows x64 BLAS, ~21 МБ)…",
        );
        let url = whisper_asset_url().unwrap_or_else(|| WHISPER_FALLBACK_URL.to_string());
        let zip = tools.join("whisper.download.zip");
        download_with_progress(
            &url,
            &zip,
            900,
            "Скачивание whisper.cpp…",
            "whisper.cpp",
            emit,
            cancel,
        )?;
        let wdir = whisper_dir();
        let _ = fs::create_dir_all(&wdir);
        extract_zip_or_err(&zip, &wdir)?;
        let _ = fs::remove_file(&zip);
        let exe = whisper_exe().ok_or_else(|| "В архиве whisper.cpp не найден whisper-cli.exe".to_string())?;
        log(
            emit,
            "INFO",
            format!("Переводчик: whisper.cpp готов ({})", exe.display()),
        );
    }
    Ok(())
}

/// Скачивает модель whisper (ggml) при необходимости. Возвращает путь к файлу модели.
pub fn ensure_model(
    opts: &TranslateOptions,
    emit: &mut dyn FnMut(TransEvent),
    cancel: &dyn Fn() -> bool,
) -> Result<PathBuf, String> {
    let path = model_path(opts);
    if path.is_file() && fs::metadata(&path).map(|m| m.len() > 50_000_000).unwrap_or(false) {
        return Ok(path);
    }
    let mdir = models_dir();
    fs::create_dir_all(&mdir).map_err(|e| e.to_string())?;
    let file = opts.model_file();
    let tmp = mdir.join(format!("{}.download", file));
    let urls = [
        format!("{}{}", MODEL_RELEASE_BASE, file),
        format!("{}{}", HF_MODEL_BASE, file),
        format!("{}{}", HF_MIRROR_BASE, file),
    ];
    let mut last_err = String::new();
    for (i, url) in urls.iter().enumerate() {
        log(
            emit,
            "INFO",
            format!("Переводчик: скачивание модели whisper {} ({})…", file, url),
        );
        match download_with_progress(
            url,
            &tmp,
            3600,
            "Скачивание модели Whisper…",
            file,
            emit,
            cancel,
        ) {
            Ok(()) => {
                let size = fs::metadata(&tmp).map(|m| m.len()).unwrap_or(0);
                if size < 50_000_000 {
                    last_err = "файл модели слишком мал".to_string();
                    let _ = fs::remove_file(&tmp);
                    continue;
                }
                copy_replace(&tmp, &path)?;
                let _ = fs::remove_file(&tmp);
                log(
                    emit,
                    "INFO",
                    format!(
                        "Переводчик: модель {} готова ({:.0} МБ)",
                        file,
                        size as f64 / 1048576.0
                    ),
                );
                return Ok(path);
            }
            Err(e) => {
                let _ = fs::remove_file(&tmp);
                if e == CANCELLED {
                    return Err(e);
                }
                last_err = e;
                if i + 1 < urls.len() {
                    log(
                        emit,
                        "WARN",
                        format!(
                            "Не удалось скачать модель с {}: {}. Пробую следующий источник…",
                            url, last_err
                        ),
                    );
                }
            }
        }
    }
    Err(format!(
        "Не удалось скачать модель whisper {}: {}",
        file, last_err
    ))
}

// ---------------------------------------------------------------- translation

fn percent_encode(text: &str) -> String {
    let mut out = String::with_capacity(text.len() * 2);
    for &b in text.as_bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char)
            }
            b' ' => out.push('+'),
            _ => out.push_str(&format!("%{:02X}", b)),
        }
    }
    out
}

fn http_json_text(agent: &ureq::Agent, url: &str, accept: &str) -> Result<String, String> {
    let resp = agent
        .get(url)
        .set("Accept", accept)
        .call()
        .map_err(|e| match e {
            ureq::Error::Status(code, _) => format!("HTTP {}", code),
            other => format!("сеть: {}", other),
        })?;
    let mut body = String::new();
    resp.into_reader()
        .take(1_000_000)
        .read_to_string(&mut body)
        .map_err(|e| e.to_string())?;
    Ok(body)
}

fn src_code(lang: &str) -> String {
    let l: String = lang
        .chars()
        .filter(|c| c.is_ascii_alphabetic())
        .take(2)
        .collect::<String>()
        .to_lowercase();
    if l.len() == 2 {
        l
    } else {
        "auto".to_string()
    }
}

/// Google Translate (неофициальный endpoint translate.googleapis.com, как в deep-translator).
fn google_gtx(text: &str, sl: &str) -> Result<String, String> {
    let agent = net::build_agent(UA_BROWSER, Some(15), 10, 15, 3);
    let url = format!(
        "https://translate.googleapis.com/translate_a/single?client=gtx&sl={}&tl=ru&dt=t&q={}",
        sl,
        percent_encode(text)
    );
    let body = http_json_text(&agent, &url, "application/json")?;
    let value: serde_json::Value =
        serde_json::from_str(&body).map_err(|e| format!("некорректный JSON: {}", e))?;
    let parts = value
        .get(0)
        .and_then(|v| v.as_array())
        .ok_or_else(|| "неожиданный ответ сервиса перевода".to_string())?;
    let mut out = String::new();
    for item in parts {
        if let Some(part) = item.get(0).and_then(|v| v.as_str()) {
            out.push_str(part);
        }
    }
    let out = out.trim().to_string();
    if out.is_empty() {
        return Err("пустой перевод".to_string());
    }
    Ok(out)
}

/// Запасной endpoint Google: clients5.google.com (dict-chrome-ex).
fn google_clients5(text: &str, sl: &str) -> Result<String, String> {
    let agent = net::build_agent(UA_BROWSER, Some(15), 10, 15, 3);
    let url = format!(
        "https://clients5.google.com/translate_a/t?client=dict-chrome-ex&sl={}&tl=ru&q={}",
        sl,
        percent_encode(text)
    );
    let body = http_json_text(&agent, &url, "application/json")?;
    let value: serde_json::Value =
        serde_json::from_str(&body).map_err(|e| format!("некорректный JSON: {}", e))?;
    let first = value.get(0).ok_or("пустой ответ")?;
    let out = if let Some(s) = first.as_str() {
        s.to_string()
    } else if let Some(arr) = first.as_array() {
        arr.get(0)
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string()
    } else {
        String::new()
    };
    let out = out.trim().to_string();
    if out.is_empty() {
        return Err("пустой перевод".to_string());
    }
    Ok(out)
}

fn html_unescape_basic(text: &str) -> String {
    text.replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&apos;", "'")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&amp;", "&")
}

/// Третий запасной сервис: MyMemory (бесплатный API без ключа).
fn mymemory(text: &str, sl: &str) -> Result<String, String> {
    let agent = net::build_agent(UA_BROWSER, Some(20), 10, 20, 3);
    let pair = format!("{}|ru", if sl == "auto" { "en" } else { sl });
    let url = format!(
        "https://api.mymemory.translated.net/get?q={}&langpair={}",
        percent_encode(text),
        percent_encode(&pair)
    );
    let body = http_json_text(&agent, &url, "application/json")?;
    let value: serde_json::Value =
        serde_json::from_str(&body).map_err(|e| format!("некорректный JSON: {}", e))?;
    let out = value
        .get("responseData")
        .and_then(|d| d.get("translatedText"))
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim()
        .to_string();
    let out = html_unescape_basic(&out);
    if out.is_empty() || out.to_lowercase().contains("query length limit") {
        return Err("пустой перевод".to_string());
    }
    Ok(out)
}

fn translate_text(text: &str, src_lang: &str) -> Result<String, String> {
    let clean: String = text.split_whitespace().collect::<Vec<_>>().join(" ");
    let sl = src_code(src_lang);
    let mut last = String::new();
    for attempt in 0..3 {
        let attempts: [(&str, Result<String, String>); 3] = [
            ("google", google_gtx(&clean, &sl)),
            ("google-clients5", google_clients5(&clean, &sl)),
            ("mymemory", mymemory(&clean, &sl)),
        ];
        for (name, res) in attempts {
            match res {
                Ok(t) if !t.trim().is_empty() => return Ok(t.trim().to_string()),
                Ok(_) => last = format!("{}: пустой ответ", name),
                Err(e) => last = format!("{}: {}", name, e),
            }
        }
        std::thread::sleep(Duration::from_millis(1500 + 1000 * attempt as u64));
    }
    Err(last)
}

// ---------------------------------------------------------------------- srt

pub fn format_srt_time(ms: i64) -> String {
    let ms = ms.max(0);
    let h = ms / 3_600_000;
    let m = (ms % 3_600_000) / 60_000;
    let s = (ms % 60_000) / 1000;
    let milli = ms % 1000;
    format!("{:02}:{:02}:{:02},{:03}", h, m, s, milli)
}

pub fn write_srt(path: &Path, cues: &[(i64, i64, String)]) -> Result<(), String> {
    let mut out = String::new();
    for (i, (start, end, text)) in cues.iter().enumerate() {
        let text = text.trim();
        if text.is_empty() {
            continue;
        }
        out.push_str(&format!(
            "{}\n{} --> {}\n{}\n\n",
            i + 1,
            format_srt_time(*start),
            format_srt_time(*end),
            text
        ));
    }
    util::write_text(path, &out).map_err(|e| e.to_string())
}

// ------------------------------------------------------------------ whisper

#[derive(Deserialize, Default)]
struct WhisperJson {
    #[serde(default)]
    result: WhisperResult,
    #[serde(default)]
    transcription: Vec<WhisperSeg>,
}

#[derive(Deserialize, Default)]
struct WhisperResult {
    #[serde(default)]
    language: String,
}

#[derive(Deserialize, Default)]
struct WhisperSeg {
    #[serde(default)]
    offsets: WhisperOffsets,
    #[serde(default)]
    text: String,
}

#[derive(Deserialize, Default)]
struct WhisperOffsets {
    #[serde(default)]
    from: i64,
    #[serde(default)]
    to: i64,
}

#[derive(Clone, Debug)]
struct Block {
    start_ms: i64,
    end_ms: i64,
    orig: String,
    ru: String,
}

fn split_long_block(block: Block) -> Vec<Block> {
    let total_chars = block.orig.chars().count();
    if total_chars <= 420 {
        return vec![block];
    }
    let words: Vec<&str> = block.orig.split_whitespace().collect();
    let mut chunks: Vec<String> = Vec::new();
    let mut cur = String::new();
    for w in words {
        if !cur.is_empty() && cur.chars().count() + w.chars().count() + 1 > 380 {
            chunks.push(std::mem::take(&mut cur));
        }
        if !cur.is_empty() {
            cur.push(' ');
        }
        cur.push_str(w);
    }
    if !cur.is_empty() {
        chunks.push(cur);
    }
    let span = (block.end_ms - block.start_ms).max(100);
    let mut out = Vec::new();
    let mut acc_chars = 0usize;
    for chunk in chunks {
        let cchars = chunk.chars().count().max(1);
        let start = block.start_ms + (span as f64 * acc_chars as f64 / total_chars as f64) as i64;
        acc_chars += cchars;
        let end = block.start_ms + (span as f64 * acc_chars as f64 / total_chars as f64) as i64;
        out.push(Block {
            start_ms: start,
            end_ms: end.max(start + 200),
            orig: chunk,
            ru: String::new(),
        });
    }
    out
}

fn group_blocks(segs: Vec<(i64, i64, String)>) -> Vec<Block> {
    let mut blocks: Vec<Block> = Vec::new();
    let mut cur: Option<Block> = None;
    for (from, to, text) in segs {
        let t = text.trim().to_string();
        if t.is_empty() {
            continue;
        }
        match cur.as_mut() {
            None => {
                cur = Some(Block {
                    start_ms: from,
                    end_ms: to,
                    orig: t,
                    ru: String::new(),
                })
            }
            Some(b) => {
                let gap = from - b.end_ms;
                let at_end = matches!(
                    b.orig.chars().last(),
                    Some('.' | '!' | '?' | '…' | '。' | '！' | '？' | ':' | ';')
                );
                let combined_len = b.orig.chars().count() + t.chars().count() + 1;
                if gap > 1100 || at_end || combined_len > 300 {
                    let done = cur.take().unwrap();
                    blocks.push(done);
                    cur = Some(Block {
                        start_ms: from,
                        end_ms: to,
                        orig: t,
                        ru: String::new(),
                    });
                } else {
                    b.end_ms = to.max(b.end_ms);
                    b.orig.push(' ');
                    b.orig.push_str(&t);
                }
            }
        }
    }
    if let Some(b) = cur {
        blocks.push(b);
    }
    let mut out: Vec<Block> = Vec::new();
    for b in blocks {
        out.extend(split_long_block(b));
    }
    out
}

// ------------------------------------------------------------- audio helpers

fn probe_duration(ffprobe: &Path, file: &Path) -> Result<f64, String> {
    let out = Command::new(ffprobe)
        .args([
            "-v",
            "error",
            "-show_entries",
            "format=duration",
            "-of",
            "default=noprint_wrappers=1:nokey=1",
        ])
        .arg(file)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .creation_flags(CREATE_NO_WINDOW)
        .output()
        .map_err(|e| format!("ffprobe: {}", e))?;
    let text = String::from_utf8_lossy(&out.stdout);
    let s = text.trim().split_whitespace().next().unwrap_or("");
    s.parse::<f64>().map_err(|_| {
        format!(
            "не удалось определить длительность видео (ffprobe: «{}»)",
            text.trim()
        )
    })
}

fn decode_to_pcm(
    ffmpeg: &Path,
    input: &Path,
    output: &Path,
    atempo: Option<f64>,
    cancel: &dyn Fn() -> bool,
) -> Result<u64, String> {
    let mut args: Vec<String> = vec![
        "-hide_banner".into(),
        "-loglevel".into(),
        "error".into(),
        "-y".into(),
        "-i".into(),
        input.display().to_string(),
    ];
    if let Some(t) = atempo {
        args.push("-filter:a".into());
        args.push(format!("atempo={:.4}", t));
    }
    args.extend([
        "-f".into(),
        "s16le".into(),
        "-ac".into(),
        "2".into(),
        "-ar".into(),
        "48000".into(),
        output.display().to_string(),
    ]);
    let (code, text) = run_capture(ffmpeg, &args, None, 180, cancel, None)?;
    if code != 0 {
        return Err(format!("ffmpeg (озвучка): {}", tail_text(&text, 200)));
    }
    let len = fs::metadata(output).map(|m| m.len()).unwrap_or(0);
    Ok(len / 4)
}

fn synth_retry(
    text: &str,
    voice: &str,
    rate: i32,
    cancel: &dyn Fn() -> bool,
) -> Result<Vec<u8>, String> {
    let clean: String = text.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut last = String::new();
    for attempt in 0..3 {
        if cancel() {
            return Err(CANCELLED.to_string());
        }
        match tts::synthesize(&clean, voice, rate, 0, 0, 45) {
            Ok(bytes) => return Ok(bytes),
            Err(e) => {
                last = e;
                std::thread::sleep(Duration::from_millis(700 + 800 * attempt as u64));
            }
        }
    }
    Err(last)
}

/// Режет текст на куски не длиннее max_len символов (лимит Google Translate TTS ~200).
fn split_tts_chunks(text: &str, max_len: usize) -> Vec<String> {
    let mut chunks: Vec<String> = Vec::new();
    let mut cur = String::new();
    for word in text.split_whitespace() {
        if word.chars().count() > max_len {
            if !cur.is_empty() {
                chunks.push(std::mem::take(&mut cur));
            }
            let mut piece = String::new();
            for ch in word.chars() {
                piece.push(ch);
                if piece.chars().count() >= max_len {
                    chunks.push(std::mem::take(&mut piece));
                }
            }
            cur = piece;
            continue;
        }
        let add = if cur.is_empty() { 0 } else { 1 } + word.chars().count();
        if cur.chars().count() + add > max_len {
            chunks.push(std::mem::take(&mut cur));
        }
        if !cur.is_empty() {
            cur.push(' ');
        }
        cur.push_str(word);
    }
    if !cur.is_empty() {
        chunks.push(cur);
    }
    chunks
}

/// Резервный синтез: Google Translate TTS (тот же голос, что в браузерном переводчике).
/// Нужен, когда edge-tts (speech.platform.bing.com) недоступен из-за блокировки/DPI:
/// возвращает MP3 (24 кГц моно), склеенный из кусков.
fn google_tts_once(text: &str, cancel: &dyn Fn() -> bool) -> Result<Vec<u8>, String> {
    let chunks = split_tts_chunks(text, 160);
    let agent = net::build_agent(UA_BROWSER, Some(20), 8, 20, 3);
    let mut out: Vec<u8> = Vec::new();
    for chunk in &chunks {
        if cancel() {
            return Err(CANCELLED.to_string());
        }
        let q = percent_encode(chunk);
        let mut last = String::new();
        let mut ok = false;
        for host in ["translate.googleapis.com", "translate.google.com"] {
            let url = format!(
                "https://{}/translate_tts?ie=UTF-8&client=tw-ob&tl=ru&q={}",
                host, q
            );
            match agent
                .get(&url)
                .set("Accept", "*/*")
                .set("Referer", "https://translate.google.com/")
                .call()
            {
                Ok(resp) => {
                    let mut data: Vec<u8> = Vec::new();
                    let r = resp.into_reader().take(4_000_000).read_to_end(&mut data);
                    if r.is_ok() && data.len() > 500 {
                        out.extend_from_slice(&data);
                        ok = true;
                        break;
                    }
                    last = format!("пустой ответ ({} байт)", data.len());
                }
                Err(ureq::Error::Status(code, _)) => last = format!("HTTP {}", code),
                Err(e) => last = format!("сеть: {}", e),
            }
        }
        if !ok {
            return Err(format!("Google TTS: {}", last));
        }
        std::thread::sleep(Duration::from_millis(60));
    }
    if out.is_empty() {
        return Err("Google TTS: пустой текст".to_string());
    }
    Ok(out)
}

fn google_tts_retry(text: &str, cancel: &dyn Fn() -> bool) -> Result<Vec<u8>, String> {
    let mut last = String::new();
    for attempt in 0..3 {
        if cancel() {
            return Err(CANCELLED.to_string());
        }
        match google_tts_once(text, cancel) {
            Ok(bytes) => return Ok(bytes),
            Err(e) => {
                if e == CANCELLED {
                    return Err(e);
                }
                last = e;
                std::thread::sleep(Duration::from_millis(600 + 700 * attempt as u64));
            }
        }
    }
    Err(last)
}

/// Синтез фразы: сначала edge-tts (нейроголос), а если он недоступен — один раз
/// переключаемся на резервный Google TTS и дальше не тратим время на повторные попытки Edge.
#[allow(clippy::too_many_arguments)]
fn synth_phrase(
    text: &str,
    voice: &str,
    rate: i32,
    edge_dead: &mut bool,
    fallback_noted: &mut bool,
    cancel: &dyn Fn() -> bool,
    emit: &mut dyn FnMut(TransEvent),
) -> Result<Vec<u8>, String> {
    let clean: String = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if !*edge_dead {
        match synth_retry(&clean, voice, rate, cancel) {
            Ok(bytes) => return Ok(bytes),
            Err(e) => {
                if cancel() || e == CANCELLED {
                    return Err(CANCELLED.to_string());
                }
                *edge_dead = true;
                if !*fallback_noted {
                    *fallback_noted = true;
                    log(
                        emit,
                        "WARN",
                        format!(
                            "edge-tts недоступен ({}); озвучиваю резервным голосом Google TTS",
                            e
                        ),
                    );
                }
            }
        }
    }
    google_tts_retry(&clean, cancel)
        .map_err(|ge| format!("edge-tts недоступен, {}", ge))
}

fn write_zeros(w: &mut BufWriter<File>, mut frames: u64, chunk: &[u8]) -> std::io::Result<()> {
    while frames > 0 {
        let n = frames.min(48000) as usize;
        w.write_all(&chunk[..n * 4])?;
        frames -= n as u64;
    }
    Ok(())
}

// ------------------------------------------------------------------ pipeline

/// Приводит вставленную пользователем строку к ссылке YouTube: допускает адрес без
/// схемы (`youtube.com/watch?v=…`, `youtu.be/…`), лишние пробелы/кавычки и текст
/// вокруг ссылки («Смотри: https://youtu.be/…»).
pub fn normalize_youtube_url(input: &str) -> Result<String, String> {
    let raw = input.trim();
    if raw.is_empty() {
        return Err("Укажите ссылку на видео YouTube".to_string());
    }
    let token = raw
        .split_whitespace()
        .find(|w| {
            let w = w.to_lowercase();
            w.contains("youtube.com") || w.contains("youtu.be")
        })
        .unwrap_or(raw);
    let token = token.trim_matches(|c: char| {
        matches!(
            c,
            '"' | '\'' | '<' | '>' | '(' | ')' | '«' | '»' | ',' | ';' | '!' | '.'
        )
    });
    let mut url = token.to_string();
    if !url.contains("://") {
        url = format!("https://{}", url);
    }
    let lower = url.to_lowercase();
    let scheme_ok = lower.starts_with("http://") || lower.starts_with("https://");
    let after_scheme = lower.split_once("://").map(|(_, r)| r).unwrap_or("");
    let host = after_scheme
        .split(['/', '?', '#'])
        .next()
        .unwrap_or("")
        .split(':')
        .next()
        .unwrap_or("");
    let host_ok = host == "youtu.be"
        || host.ends_with(".youtu.be")
        || host == "youtube.com"
        || host.ends_with(".youtube.com");
    if !scheme_ok || !host_ok {
        return Err(format!(
            "Это не похоже на ссылку YouTube: «{}». Пример: https://www.youtube.com/watch?v=…",
            raw
        ));
    }
    Ok(url)
}

/// Достаёт ID видео YouTube из ссылки (youtu.be/ID, watch?v=ID, shorts/ID, embed/ID, live/ID).
pub fn youtube_video_id(url: &str) -> Option<String> {
    let cleaned = normalize_youtube_url(url).ok()?;
    let lower = cleaned.to_lowercase();
    let after_lower = lower.split_once("://").map(|(_, r)| r).unwrap_or(&lower);
    let host = after_lower.split('/').next().unwrap_or("").split(':').next().unwrap_or("");
    let after_orig = cleaned
        .split_once("://")
        .map(|(_, r)| r)
        .unwrap_or(&cleaned);
    let rest = after_orig.split_once('/').map(|(_, r)| r).unwrap_or("");
    let is_short = host == "youtu.be" || host.ends_with(".youtu.be");
    let candidate = if is_short {
        rest.split(['?', '#', '/']).next().unwrap_or("")
    } else if host == "youtube.com" || host.ends_with(".youtube.com") {
        let path = rest.split(['?', '#']).next().unwrap_or("");
        let query = rest.split_once('?').map(|(_, q)| q).unwrap_or("");
        let query = query.split('#').next().unwrap_or("");
        let mut segs = path.split('/');
        let first = segs.next().unwrap_or("");
        if first == "watch" {
            query
                .split('&')
                .find_map(|kv| kv.strip_prefix("v="))
                .unwrap_or("")
        } else if ["shorts", "embed", "live", "v", "e"].contains(&first) {
            segs.next().unwrap_or("")
        } else {
            ""
        }
    } else {
        ""
    };
    let id: String = candidate
        .chars()
        .take_while(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_')
        .collect();
    if (6..=20).contains(&id.len()) {
        Some(id)
    } else {
        None
    }
}

/// Скачивает видео с YouTube (≤720p, приоритет H.264/MP4) во временную папку.
fn download_video_source(
    ytdlp: &Path,
    url: &str,
    tmp: &Path,
    emit: &mut dyn FnMut(TransEvent),
    cancel: &dyn Fn() -> bool,
) -> Result<PathBuf, String> {
    stage(emit, "Скачивание видео с YouTube…", None, "yt-dlp");
    let out_tpl = tmp.join("source.%(ext)s");
    let args: Vec<String> = vec![
        "--no-playlist".into(),
        "--no-warnings".into(),
        "--newline".into(),
        "-f".into(),
        "bv*[ext=mp4][vcodec^=avc1][height<=720]+ba[ext=m4a]/bv*[ext=mp4][height<=720]+ba[ext=m4a]/b[ext=mp4][height<=720]/b".into(),
        "--merge-output-format".into(),
        "mp4".into(),
        "--ffmpeg-location".into(),
        tools_dir().display().to_string(),
        "-o".into(),
        out_tpl.display().to_string(),
        url.to_string(),
    ];
    let mut last_pct = -1i32;
    let mut on_tail = |tail: &str| {
        if let Some(p) = last_percent(tail) {
            let pct = (p * 100.0) as i32;
            if pct / 2 != last_pct / 2 {
                last_pct = pct;
                emit(TransEvent::Stage {
                    name: "Скачивание видео с YouTube…",
                    frac: Some(p),
                    detail: format!("yt-dlp: {}%", pct),
                });
            }
        }
    };
    let (code, text) = run_capture(ytdlp, &args, None, 1800, cancel, Some(&mut on_tail))?;
    if code != 0 {
        return Err(format!(
            "yt-dlp завершился с ошибкой (код {}): {}",
            code,
            tail_text(&text, 500)
        ));
    }
    let source = ["mp4", "mkv", "webm", "mov"]
        .iter()
        .map(|ext| tmp.join(format!("source.{}", ext)))
        .find(|p| p.is_file())
        .ok_or_else(|| format!("yt-dlp не создал файл видео: {}", tail_text(&text, 400)))?;
    log(emit, "INFO", format!("Видео скачано: {}", source.display()));
    Ok(source)
}

/// Название и длительность видео через yt-dlp (нужны Яндексу для запроса перевода).
fn fetch_video_meta(ytdlp: &Path, url: &str, cancel: &dyn Fn() -> bool) -> (String, f64) {
    const SEP: &str = "|||YTSEP|||";
    let args: Vec<String> = vec![
        "--no-playlist".into(),
        "--no-warnings".into(),
        "--skip-download".into(),
        "--print".into(),
        format!("%(title)s{}%(duration)s", SEP),
        url.to_string(),
    ];
    if let Ok((0, text)) = run_capture(ytdlp, &args, None, 90, cancel, None) {
        if let Some(line) = text.lines().rev().find(|l| l.contains(SEP)) {
            if let Some((title, dur)) = line.split_once(SEP) {
                let d = dur.trim().parse::<f64>().unwrap_or(0.0);
                let title: String = title.trim().chars().take(200).collect();
                return (title, if d.is_finite() && d > 0.5 { d } else { 310.0 });
            }
        }
    }
    (String::new(), 310.0)
}

/// Перевод и нейроозвучка через Яндекс (как в Яндекс Браузере): видео + отдельная русская
/// дорожка без примеси оригинала + субтитры Яндекса (если есть).
pub fn translate_via_yandex(
    url: &str,
    opts: &TranslateOptions,
    emit: &mut dyn FnMut(TransEvent),
    cancel: &dyn Fn() -> bool,
) -> Result<TranslateResult, String> {
    let video_id = youtube_video_id(url).ok_or("не удалось определить ID видео YouTube")?;
    let canonical = format!("https://youtu.be/{}", video_id);
    ensure_sidecars(emit, cancel, false)?;
    let ytdlp = yt_dlp_path();
    let ffmpeg = ffmpeg_path();
    let ffprobe = ffprobe_path();
    if cancel() {
        return Err(CANCELLED.to_string());
    }
    stage(emit, "Яндекс: подготовка…", None, "yt-dlp");
    let (title, meta_duration) = fetch_video_meta(&ytdlp, url, cancel);
    if cancel() {
        return Err(CANCELLED.to_string());
    }
    if !title.is_empty() {
        log(
            emit,
            "INFO",
            format!("Яндекс: видео «{}» (~{:.0} с)", title, meta_duration),
        );
    }

    let stamp = util::now_stamp();
    let tmp = translations_dir().join(format!(".tmp-{}", stamp));
    let out_dir = translations_dir().join(&stamp);
    let _ = fs::create_dir_all(&tmp);
    let _ = fs::create_dir_all(&out_dir);

    let result: Result<TranslateResult, String> = (|| {
        // 1. Видео
        let source = download_video_source(&ytdlp, url, &tmp, emit, cancel)?;
        let probed = probe_duration(&ffprobe, &source).unwrap_or(0.0);
        let duration = if probed > 0.5 { probed } else { meta_duration };
        log(emit, "INFO", format!("Длительность видео: {:.1} с", duration));

        // 2. Запрос перевода в Яндекс и ожидание озвучки
        stage(emit, "Яндекс: перевод и озвучка…", Some(0.25), "yandex");
        let mut audio_uploaded = false;
        let mut err_streak = 0u32;
        let mut partial_url: Option<String> = None;
        let mut detected_lang: Option<String> = None;
        let loop_started = Instant::now();
        let mut polls = 0u32;
        let ya_url: String = loop {
            if cancel() {
                return Err(CANCELLED.to_string());
            }
            if loop_started.elapsed() > Duration::from_secs(1500) {
                if let Some(u) = partial_url.take() {
                    log(
                        emit,
                        "WARN",
                        "Яндекс: полный перевод не готов за 25 минут — использую доступную часть озвучки",
                    );
                    break u;
                }
                return Err("Яндекс: превышено время ожидания перевода (25 мин)".to_string());
            }
            // firstRequest всегда true: при false Яндекс сейчас отвечает HTTP 400.
            let resp = match yandex::translate_video(
                &canonical,
                duration,
                "en",
                "ru",
                &title,
                true,
            ) {
                Ok(r) => {
                    err_streak = 0;
                    r
                }
                Err(e) => {
                    if cancel() {
                        return Err(CANCELLED.to_string());
                    }
                    err_streak += 1;
                    // Сразу после загрузки аудио Яндекс может короткое время отвечать 400 —
                    // повторяем запрос статуса несколько раз.
                    if audio_uploaded && err_streak <= 6 {
                        if err_streak <= 2 {
                            yandex::reset_session();
                        }
                        log(
                            emit,
                            "WARN",
                            format!("Яндекс: статус недоступен ({}), повтор через 3 с…", e),
                        );
                        if !yandex::sleep_cancellable(3.0, cancel) {
                            return Err(CANCELLED.to_string());
                        }
                        continue;
                    }
                    return Err(format!("Яндекс: {}", e));
                }
            };
            if let Some(l) = &resp.language {
                if !l.is_empty() {
                    detected_lang = Some(l.clone());
                }
            }
            polls += 1;
            match resp.status {
                yandex::ST_FINISHED => {
                    let u = resp.url.clone().ok_or_else(|| {
                        "Яндекс: перевод готов, но ссылка на озвучку не получена".to_string()
                    })?;
                    break u;
                }
                yandex::ST_PART_CONTENT => {
                    if let Some(u) = &resp.url {
                        partial_url = Some(u.clone());
                    }
                    let rem = resp.remaining_time.unwrap_or(0);
                    if rem <= 0 || polls > 80 {
                        let u = partial_url.clone().ok_or_else(|| {
                            "Яндекс: ссылка на озвучку не получена".to_string()
                        })?;
                        log(
                            emit,
                            "WARN",
                            "Яндекс: доступна только часть озвучки (первые ~10 минут видео)",
                        );
                        break u;
                    }
                    let wait = rem.clamp(3, 10) as f64;
                    stage(
                        emit,
                        "Яндекс: перевод и озвучка…",
                        Some(0.6),
                        format!("готово частично, ждём полный перевод (~{} с)", rem.max(0)),
                    );
                    if !yandex::sleep_cancellable(wait, cancel) {
                        return Err(CANCELLED.to_string());
                    }
                }
                yandex::ST_WAITING | yandex::ST_LONG_WAITING => {
                    let rem = resp.remaining_time.unwrap_or(10);
                    let wait = rem.clamp(3, 10) as f64;
                    let mut frac: f32 = 0.45;
                    if duration > 0.5 && rem > 0 {
                        frac = (1.0 - (rem as f32 / duration as f32)).clamp(0.1, 0.9);
                    }
                    stage(
                        emit,
                        "Яндекс: перевод и озвучка…",
                        Some(frac),
                        format!("осталось ~{} с", rem.max(0)),
                    );
                    if !yandex::sleep_cancellable(wait, cancel) {
                        return Err(CANCELLED.to_string());
                    }
                }
                yandex::ST_AUDIO_REQUESTED => {
                    if audio_uploaded {
                        if !yandex::sleep_cancellable(4.0, cancel) {
                            return Err(CANCELLED.to_string());
                        }
                        continue;
                    }
                    if resp.translation_id.is_empty() {
                        return Err("Яндекс: не получен идентификатор перевода".to_string());
                    }
                    // Яндекс просит исходное аудио (новые видео): скачиваем и отправляем чанками.
                    stage(
                        emit,
                        "Яндекс: скачивание исходного аудио…",
                        Some(0.3),
                        "yt-dlp",
                    );
                    let adir = tmp.join("audio_src");
                    let _ = fs::create_dir_all(&adir);
                    let args: Vec<String> = vec![
                        "--no-playlist".into(),
                        "--no-warnings".into(),
                        "-f".into(),
                        "bestaudio[ext=m4a]/bestaudio".into(),
                        "-o".into(),
                        adir.join("audio.%(ext)s").display().to_string(),
                        canonical.clone(),
                    ];
                    let (code, text) = run_capture(&ytdlp, &args, None, 1800, cancel, None)?;
                    if code != 0 {
                        return Err(format!(
                            "yt-dlp (аудио для Яндекса): {}",
                            tail_text(&text, 300)
                        ));
                    }
                    let audio_path = fs::read_dir(&adir)
                        .ok()
                        .and_then(|rd| {
                            rd.filter_map(|e| e.ok().map(|e| e.path())).find(|p| {
                                p.is_file()
                                    && !p
                                        .file_name()
                                        .map(|n| n.to_string_lossy().contains("part"))
                                        .unwrap_or(false)
                            })
                        })
                        .ok_or("не найден скачанный аудиофайл для Яндекса")?;
                    let audio_bytes = fs::read(&audio_path).map_err(|e| format!("аудио: {}", e))?;
                    log(
                        emit,
                        "INFO",
                        format!(
                            "Яндекс: отправка исходного аудио ({:.1} МБ)…",
                            audio_bytes.len() as f64 / 1048576.0
                        ),
                    );
                    let mut last_bucket = -1i32;
                    let mut on_up = |done: usize, total: usize| -> bool {
                        if cancel() {
                            return false;
                        }
                        let f = done as f32 / total.max(1) as f32;
                        let bucket = (f * 100.0) as i32;
                        if bucket / 2 != last_bucket / 2 {
                            last_bucket = bucket;
                            emit(TransEvent::Stage {
                                name: "Яндекс: отправка аудио…",
                                frac: Some(f),
                                detail: format!(
                                    "{:.1} / {:.1} МБ",
                                    done as f64 / 1048576.0,
                                    total as f64 / 1048576.0
                                ),
                            });
                        }
                        true
                    };
                    yandex::upload_audio(&canonical, &resp.translation_id, &audio_bytes, &mut on_up)
                        .map_err(|e| {
                            if e == yandex::CANCELLED {
                                CANCELLED.to_string()
                            } else {
                                format!("загрузка аудио в Яндекс: {}", e)
                            }
                        })?;
                    let _ = fs::remove_file(&audio_path);
                    audio_uploaded = true;
                    yandex::reset_session();
                    log(
                        emit,
                        "INFO",
                        "Яндекс: аудио отправлено, сервер переводит и озвучивает видео…",
                    );
                    if !yandex::sleep_cancellable(3.0, cancel) {
                        return Err(CANCELLED.to_string());
                    }
                }
                yandex::ST_SESSION_REQUIRED => {
                    return Err("Яндекс требует вход в аккаунт (SESSION_REQUIRED)".to_string());
                }
                yandex::ST_FAILED => {
                    let msg = resp.message.clone().unwrap_or_default();
                    return Err(format!(
                        "Яндекс не смог перевести видео{}",
                        if msg.is_empty() {
                            String::new()
                        } else {
                            format!(": {}", msg)
                        }
                    ));
                }
                other => {
                    return Err(format!(
                        "Яндекс: неизвестный статус {}{}",
                        other,
                        resp.message
                            .map(|m| format!(" ({})", m))
                            .unwrap_or_default()
                    ));
                }
            }
        };

        // 3. Скачивание озвучки
        stage(emit, "Яндекс: скачивание озвучки…", Some(0.85), "yandex");
        let ya_mp3 = tmp.join("yandex_voice.mp3");
        {
            let mut last_bucket = -1i32;
            let mut on_dl = |received: u64, total: u64| -> bool {
                if cancel() {
                    return false;
                }
                let bucket = (received / (256 * 1024)) as i32;
                if bucket != last_bucket {
                    last_bucket = bucket;
                    let frac = if total > 0 {
                        Some((received as f32 / total as f32).clamp(0.0, 1.0))
                    } else {
                        None
                    };
                    let detail = if total > 0 {
                        format!(
                            "{:.1} / {:.1} МБ",
                            received as f64 / 1048576.0,
                            total as f64 / 1048576.0
                        )
                    } else {
                        format!("{:.1} МБ", received as f64 / 1048576.0)
                    };
                    emit(TransEvent::Stage {
                        name: "Яндекс: скачивание озвучки…",
                        frac,
                        detail,
                    });
                }
                true
            };
            match net::download_file(&ya_url, &ya_mp3, UA_BROWSER, 900, &mut on_dl) {
                Ok(_) => {}
                Err(e) => {
                    if e.contains("тменено") || cancel() {
                        return Err(CANCELLED.to_string());
                    }
                    return Err(format!("скачивание озвучки Яндекса: {}", e));
                }
            }
        }
        if fs::metadata(&ya_mp3).map(|m| m.len()).unwrap_or(0) < 1000 {
            return Err("Яндекс вернул пустой аудиофайл".to_string());
        }

        // 4. Субтитры Яндекса (русские и оригинальные), если доступны
        stage(emit, "Скачивание субтитров…", Some(0.92), "yandex");
        let lang = detected_lang.clone().unwrap_or_else(|| "en".to_string());
        match yandex::get_subtitles(&canonical, &lang) {
            Ok(subs) if !subs.waiting && !subs.tracks.is_empty() => {
                let mut have_ru = false;
                if let Some(ru) = subs
                    .tracks
                    .iter()
                    .find(|t| t.translated_language == "ru" && !t.translated_url.is_empty())
                {
                    match yandex::fetch_text(&ru.translated_url, 30)
                        .and_then(|j| yandex::subtitles_json_to_srt(&j))
                    {
                        Ok(srt) if !srt.trim().is_empty() => {
                            let _ = fs::write(out_dir.join("video.ru.srt"), srt);
                            have_ru = true;
                        }
                        Ok(_) => {}
                        Err(e) => log(emit, "DEBUG", format!("Субтитры Яндекс (ru): {}", e)),
                    }
                }
                let orig = subs
                    .tracks
                    .iter()
                    .find(|t| t.translated_language == lang && !t.translated_url.is_empty())
                    .or_else(|| {
                        subs.tracks
                            .iter()
                            .find(|t| t.language == lang && !t.translated_url.is_empty())
                    });
                let mut have_orig = false;
                if let Some(o) = orig {
                    match yandex::fetch_text(&o.translated_url, 30)
                        .and_then(|j| yandex::subtitles_json_to_srt(&j))
                    {
                        Ok(srt) if !srt.trim().is_empty() => {
                            let _ = fs::write(out_dir.join("video.orig.srt"), srt);
                            have_orig = true;
                        }
                        Ok(_) => {}
                        Err(e) => log(emit, "DEBUG", format!("Субтитры Яндекс (orig): {}", e)),
                    }
                }
                if have_ru || have_orig {
                    log(emit, "INFO", "Субтитры Яндекса сохранены");
                }
            }
            Ok(_) => log(emit, "DEBUG", "Субтитры Яндекса ещё не готовы"),
            Err(e) => log(emit, "DEBUG", format!("Субтитры Яндекса недоступны: {}", e)),
        }

        // 5. Финальный MP4: видео + Оригинал + Русский перевод (Яндекс), без примеси оригинала
        stage(emit, "Сборка MP4 (2 аудиодорожки)…", Some(0.95), "mux");
        let video_out = out_dir.join("video.mp4");
        let build_mux = |orig_audio_copy: bool, cancel: &dyn Fn() -> bool| -> Result<(i32, String), String> {
            let mut args: Vec<String> = vec![
                "-hide_banner".into(),
                "-loglevel".into(),
                "error".into(),
                "-y".into(),
                "-i".into(),
                source.display().to_string(),
                "-i".into(),
                ya_mp3.display().to_string(),
                "-map".into(),
                "0:v:0".into(),
                "-map".into(),
                "0:a:0".into(),
                "-map".into(),
                "1:a:0".into(),
                "-c:v".into(),
                "copy".into(),
            ];
            if orig_audio_copy {
                args.extend(["-c:a:0".into(), "copy".into()]);
            } else {
                args.extend(["-c:a:0".into(), "aac".into(), "-b:a:0".into(), "192k".into()]);
            }
            args.extend([
                "-c:a:1".into(),
                "aac".into(),
                "-b:a:1".into(),
                "192k".into(),
                "-metadata:s:a:0".into(),
                "title=Оригинал".into(),
                "-metadata:s:a:1".into(),
                "language=rus".into(),
                "-metadata:s:a:1".into(),
                "title=Русский перевод (Яндекс)".into(),
                "-disposition:a:0".into(),
                "default".into(),
                "-disposition:a:1".into(),
                "0".into(),
                "-movflags".into(),
                "+faststart".into(),
                video_out.display().to_string(),
            ]);
            run_capture(&ffmpeg, &args, None, 1800, cancel, None)
        };
        let (mut code, mut text) = build_mux(true, cancel)?;
        if code != 0 {
            log(
                emit,
                "WARN",
                format!(
                    "Копирование оригинальной дорожки не удалось ({}), перекодирую её в AAC…",
                    tail_text(&text, 160)
                ),
            );
            let (code2, text2) = build_mux(false, cancel)?;
            code = code2;
            text = text2;
        }
        if code != 0 {
            return Err(format!("ffmpeg (сборка MP4): {}", tail_text(&text, 400)));
        }

        if opts.dub_file {
            stage(emit, "Сборка файла-дубляжа…", Some(0.98), "dub");
            let dub_out = out_dir.join("video.dub.mp4");
            let args: Vec<String> = vec![
                "-hide_banner".into(),
                "-loglevel".into(),
                "error".into(),
                "-y".into(),
                "-i".into(),
                source.display().to_string(),
                "-i".into(),
                ya_mp3.display().to_string(),
                "-map".into(),
                "0:v:0".into(),
                "-map".into(),
                "1:a:0".into(),
                "-c:v".into(),
                "copy".into(),
                "-c:a".into(),
                "aac".into(),
                "-b:a".into(),
                "192k".into(),
                "-metadata:s:a:0".into(),
                "language=rus".into(),
                "-metadata:s:a:0".into(),
                "title=Русский перевод (Яндекс)".into(),
                "-movflags".into(),
                "+faststart".into(),
                dub_out.display().to_string(),
            ];
            let (code, text) = run_capture(&ffmpeg, &args, None, 1800, cancel, None)?;
            if code != 0 {
                log(
                    emit,
                    "WARN",
                    format!("Не удалось собрать файл-дубляж: {}", tail_text(&text, 200)),
                );
            }
        }

        log(emit, "INFO", format!("Готово: {}", video_out.display()));
        Ok(TranslateResult::from_video(&video_out))
    })();

    util::remove_dir_quiet(&tmp);
    if result.is_err() {
        util::remove_dir_quiet(&out_dir);
    }
    result
}

/// Полный конвейер: YouTube URL → MP4 с русской дорожкой + SRT.
/// По умолчанию сначала пробует Яндекс (нейроозвучка), при неудаче — Whisper + Google Translate.
pub fn translate_url(
    url: &str,
    opts: &TranslateOptions,
    emit: &mut dyn FnMut(TransEvent),
    cancel: &dyn Fn() -> bool,
) -> Result<TranslateResult, String> {
    let url = normalize_youtube_url(url)?;
    log(emit, "INFO", format!("Переводчик: старт для {}", url));
    if opts.engine.trim().to_lowercase() != "whisper" {
        match translate_via_yandex(&url, opts, emit, cancel) {
            Ok(res) => return Ok(res),
            Err(e) if e == CANCELLED => return Err(e),
            Err(e) => {
                if cancel() {
                    return Err(CANCELLED.to_string());
                }
                log(
                    emit,
                    "WARN",
                    format!(
                        "Яндекс-перевод не удался ({}). Пробую запасной вариант: Whisper + Google Translate…",
                        e
                    ),
                );
            }
        }
    }
    ensure_sidecars(emit, cancel, true)?;
    let model = ensure_model(opts, emit, cancel)?;
    let ytdlp = yt_dlp_path();
    let ffmpeg = ffmpeg_path();
    let ffprobe = ffprobe_path();
    let whisper_exe = whisper_exe().ok_or("whisper-cli.exe не найден")?;
    if cancel() {
        return Err(CANCELLED.to_string());
    }

    let stamp = util::now_stamp();
    let tmp = translations_dir().join(format!(".tmp-{}", stamp));
    let out_dir = translations_dir().join(&stamp);
    let _ = fs::create_dir_all(&tmp);
    let _ = fs::create_dir_all(&out_dir);

    let result: Result<TranslateResult, String> = (|| {
        // 1. Скачивание видео
        let source = download_video_source(&ytdlp, &url, &tmp, emit, cancel)?;
        let duration = probe_duration(&ffprobe, &source)?;
        if duration < 0.5 {
            return Err("Слишком короткое видео".to_string());
        }
        log(emit, "INFO", format!("Длительность видео: {:.1} с", duration));

        // 2. Аудио 16 кГц моно для whisper
        stage(emit, "Подготовка аудио…", None, "ffmpeg");
        let audio_wav = tmp.join("audio16k.wav");
        let args: Vec<String> = vec![
            "-hide_banner".into(),
            "-loglevel".into(),
            "error".into(),
            "-y".into(),
            "-i".into(),
            source.display().to_string(),
            "-vn".into(),
            "-ac".into(),
            "1".into(),
            "-ar".into(),
            "16000".into(),
            "-c:a".into(),
            "pcm_s16le".into(),
            audio_wav.display().to_string(),
        ];
        let (code, text) = run_capture(&ffmpeg, &args, None, 300, cancel, None)?;
        if code != 0 {
            return Err(format!(
                "ffmpeg (подготовка аудио): {}",
                tail_text(&text, 300)
            ));
        }

        // 3. Распознавание речи
        stage(emit, "Распознавание речи (Whisper)…", None, "whisper.cpp");
        let threads = std::thread::available_parallelism()
            .map(|n| n.get().min(8))
            .unwrap_or(6);
        let of_prefix = tmp.join("whisper");
        let args: Vec<String> = vec![
            "-m".into(),
            model.display().to_string(),
            "-f".into(),
            audio_wav.display().to_string(),
            "-l".into(),
            "auto".into(),
            "-t".into(),
            threads.to_string(),
            "-oj".into(),
            "-osrt".into(),
            "-of".into(),
            of_prefix.display().to_string(),
        ];
        let mut last_pct = -1i32;
        let mut on_tail = |tail: &str| {
            if let Some(p) = last_percent(tail) {
                let pct = (p * 100.0) as i32;
                if pct / 2 != last_pct / 2 {
                    last_pct = pct;
                    emit(TransEvent::Stage {
                        name: "Распознавание речи (Whisper)…",
                        frac: Some(p),
                        detail: format!("whisper.cpp: {}%", pct),
                    });
                }
            }
        };
        let whisper_cwd = whisper_exe.parent().map(|p| p.to_path_buf());
        let started = Instant::now();
        let (code, text) = run_capture(
            &whisper_exe,
            &args,
            whisper_cwd.as_deref(),
            7200,
            cancel,
            Some(&mut on_tail),
        )?;
        if code != 0 {
            return Err(format!(
                "whisper.cpp завершился с ошибкой (код {}): {}",
                code,
                tail_text(&text, 400)
            ));
        }
        let json_path = tmp.join("whisper.json");
        let json_text = fs::read_to_string(&json_path).map_err(|e| {
            format!(
                "whisper.cpp не создал JSON ({}): {}",
                e,
                tail_text(&text, 300)
            )
        })?;
        let wj: WhisperJson = serde_json::from_str(&json_text)
            .map_err(|e| format!("некорректный JSON whisper.cpp: {}", e))?;
        let lang = wj.result.language.to_lowercase();
        log(
            emit,
            "INFO",
            format!(
                "Речь распознана за {:.0} с; язык: {}; сегментов: {}",
                started.elapsed().as_secs_f32(),
                if lang.is_empty() { "?" } else { &lang },
                wj.transcription.len()
            ),
        );
        let segs: Vec<(i64, i64, String)> = wj
            .transcription
            .into_iter()
            .map(|s| (s.offsets.from, s.offsets.to, s.text))
            .collect();
        let mut blocks = group_blocks(segs);
        if blocks.is_empty() {
            return Err("Whisper не распознал речь в этом видео".to_string());
        }
        log(
            emit,
            "INFO",
            format!("Фраз для перевода/озвучки: {}", blocks.len()),
        );

        let is_russian = lang.starts_with("ru");

        // 4. Перевод
        if is_russian {
            log(emit, "INFO", "Видео уже на русском — перевод и озвучка не требуются");
            for b in blocks.iter_mut() {
                b.ru = b.orig.clone();
            }
        } else {
            stage(emit, "Перевод на русский…", Some(0.0), "Google Translate");
            let total = blocks.len();
            let mut failed = 0usize;
            for i in 0..total {
                if cancel() {
                    return Err(CANCELLED.to_string());
                }
                stage(
                    emit,
                    "Перевод на русский…",
                    Some(i as f32 / total as f32),
                    format!("{}/{}", i + 1, total),
                );
                match translate_text(&blocks[i].orig, &lang) {
                    Ok(t) => blocks[i].ru = t,
                    Err(e) => {
                        failed += 1;
                        log(
                            emit,
                            "WARN",
                            format!("Фраза {} не переведена ({}): оставлен оригинал", i + 1, e),
                        );
                        blocks[i].ru = blocks[i].orig.clone();
                    }
                }
                std::thread::sleep(Duration::from_millis(80));
            }
            if failed == total {
                return Err("Сервис перевода недоступен".to_string());
            }
            log(
                emit,
                "INFO",
                format!("Перевод готов (не переведено фраз: {})", failed),
            );
        }

        // 5. Субтитры
        let cues_ru: Vec<(i64, i64, String)> = blocks
            .iter()
            .map(|b| (b.start_ms, b.end_ms, b.ru.clone()))
            .collect();
        let cues_orig: Vec<(i64, i64, String)> = blocks
            .iter()
            .map(|b| (b.start_ms, b.end_ms, b.orig.clone()))
            .collect();
        let srt_ru_tmp = tmp.join("ru.srt");
        let srt_orig_tmp = tmp.join("orig.srt");
        write_srt(&srt_ru_tmp, &cues_ru)?;
        write_srt(&srt_orig_tmp, &cues_orig)?;
        let srt_ru_out = out_dir.join("video.ru.srt");
        let srt_orig_out = out_dir.join("video.orig.srt");
        copy_replace(&srt_ru_tmp, &srt_ru_out)?;
        copy_replace(&srt_orig_tmp, &srt_orig_out)?;

        // Если видео уже русское — просто кладём исходник как video.mp4 с одной дорожкой.
        if is_russian {
            stage(emit, "Сохранение видео…", None, "copy");
            let video_out = out_dir.join("video.mp4");
            if source
                .extension()
                .map(|e| e.eq_ignore_ascii_case("mp4"))
                .unwrap_or(false)
            {
                copy_replace(&source, &video_out)?;
            } else {
                let args: Vec<String> = vec![
                    "-hide_banner".into(),
                    "-loglevel".into(),
                    "error".into(),
                    "-y".into(),
                    "-i".into(),
                    source.display().to_string(),
                    "-c".into(),
                    "copy".into(),
                    video_out.display().to_string(),
                ];
                let (code, text) = run_capture(&ffmpeg, &args, None, 300, cancel, None)?;
                if code != 0 {
                    return Err(format!("ffmpeg (remux): {}", tail_text(&text, 300)));
                }
            }
            log(emit, "INFO", format!("Готово: {}", video_out.display()));
            return Ok(TranslateResult::from_video(&video_out));
        }

        // 6. Озвучка edge-tts с подгонкой длительности
        let voice_label = tts::VOICES
            .iter()
            .find(|(v, _)| *v == opts.voice)
            .map(|(_, l)| *l)
            .unwrap_or("голос");
        let total = blocks.len();
        let mut clip_pcms: Vec<PathBuf> = Vec::new();
        let mut edge_dead = false;
        let mut fallback_noted = false;
        for i in 0..total {
            if cancel() {
                return Err(CANCELLED.to_string());
            }
            stage(
                emit,
                if edge_dead {
                    "Озвучка (Google TTS)…"
                } else {
                    "Озвучка (edge-tts)…"
                },
                Some(i as f32 / total as f32),
                format!("{}/{} · {}", i + 1, total, voice_label),
            );
            let start_s = blocks[i].start_ms.max(0) as f64 / 1000.0;
            let next_s = if i + 1 < total {
                blocks[i + 1].start_ms.max(0) as f64 / 1000.0
            } else {
                duration
            };
            let window = (next_s - start_s).max(0.8);
            let mp3_path = tmp.join(format!("clip_{:03}.mp3", i));
            let mp3 = synth_phrase(
                &blocks[i].ru,
                &opts.voice,
                0,
                &mut edge_dead,
                &mut fallback_noted,
                cancel,
                emit,
            )?;
            fs::write(&mp3_path, &mp3).map_err(|e| e.to_string())?;
            let pcm_path = tmp.join(format!("clip_{:03}.pcm", i));
            let mut frames = decode_to_pcm(&ffmpeg, &mp3_path, &pcm_path, None, cancel)?;
            let mut dur = frames as f64 / 48000.0;
            if dur > window * 1.12 && !edge_dead {
                // Сначала ускоряем сам голос (rate) — звучит естественнее, чем atempo.
                // Google TTS не умеет rate, поэтому для резервного голоса остаётся atempo ниже.
                let rate = ((((dur / window) - 1.0) * 100.0).ceil() as i32 + 3).clamp(5, 35);
                if let Ok(mp3b) = synth_phrase(
                    &blocks[i].ru,
                    &opts.voice,
                    rate,
                    &mut edge_dead,
                    &mut fallback_noted,
                    cancel,
                    emit,
                ) {
                    if fs::write(&mp3_path, &mp3b).is_ok() {
                        if let Ok(f2) = decode_to_pcm(&ffmpeg, &mp3_path, &pcm_path, None, cancel) {
                            frames = f2;
                            dur = frames as f64 / 48000.0;
                        }
                    }
                }
            }
            if dur > window * 1.02 {
                let ratio = (dur / window).clamp(1.0, 1.6);
                if ratio > 1.02 {
                    if let Ok(f3) =
                        decode_to_pcm(&ffmpeg, &mp3_path, &pcm_path, Some(ratio), cancel)
                    {
                        frames = f3;
                        dur = frames as f64 / 48000.0;
                    }
                }
            }
            let _ = (frames, dur);
            clip_pcms.push(pcm_path);
        }

        // 7. Сборка дорожки голоса (WAV 48 кГц stereo 16 бит) по таймлайну
        stage(emit, "Сборка русской дорожки…", None, "timeline");
        let voice_wav = tmp.join("voice.wav");
        let total_frames = (duration * 48000.0).ceil() as u64;
        let data_size = total_frames.saturating_mul(4);
        {
            let f = File::create(&voice_wav).map_err(|e| e.to_string())?;
            let mut w = BufWriter::new(f);
            let io = |e: std::io::Error| e.to_string();
            w.write_all(b"RIFF").map_err(io)?;
            w.write_all(&(36u64.saturating_add(data_size).min(u32::MAX as u64) as u32).to_le_bytes())
                .map_err(io)?;
            w.write_all(b"WAVEfmt ").map_err(io)?;
            w.write_all(&16u32.to_le_bytes()).map_err(io)?;
            w.write_all(&1u16.to_le_bytes()).map_err(io)?;
            w.write_all(&2u16.to_le_bytes()).map_err(io)?;
            w.write_all(&48000u32.to_le_bytes()).map_err(io)?;
            w.write_all(&(48000u32 * 4).to_le_bytes()).map_err(io)?;
            w.write_all(&4u16.to_le_bytes()).map_err(io)?;
            w.write_all(&16u16.to_le_bytes()).map_err(io)?;
            w.write_all(b"data").map_err(io)?;
            w.write_all(&(data_size.min(u32::MAX as u64) as u32).to_le_bytes())
                .map_err(io)?;
            let zero_chunk = vec![0u8; 4 * 48000];
            let mut cursor: u64 = 0;
            for i in 0..total {
                if cancel() {
                    return Err(CANCELLED.to_string());
                }
                let start_frame =
                    ((blocks[i].start_ms.max(0) as f64 / 1000.0) * 48000.0).round() as u64;
                let start_frame = start_frame.max(cursor).min(total_frames);
                write_zeros(&mut w, start_frame - cursor, &zero_chunk).map_err(io)?;
                let pcm = fs::read(&clip_pcms[i]).map_err(|e| e.to_string())?;
                let frames_avail = pcm.len() as u64 / 4;
                let take = frames_avail.min(total_frames.saturating_sub(start_frame));
                w.write_all(&pcm[..(take * 4) as usize]).map_err(io)?;
                cursor = start_frame + take;
            }
            if cursor < total_frames {
                write_zeros(&mut w, total_frames - cursor, &zero_chunk).map_err(io)?;
            }
            w.flush().map_err(io)?;
        }

        // 8. Русская дорожка = только голос перевода (оригинал не подмешиваем, чтобы не было
        // слышно оригинальную речь; оригинал остаётся отдельной дорожкой «Оригинал»).
        let ru_track = voice_wav;

        // 9. Финальный MP4 с двумя дорожками
        stage(emit, "Сборка MP4 (2 аудиодорожки)…", None, "mux");
        let video_out = out_dir.join("video.mp4");
        let build_mux = |orig_audio_copy: bool, cancel: &dyn Fn() -> bool| -> Result<(i32, String), String> {
            let mut args: Vec<String> = vec![
                "-hide_banner".into(),
                "-loglevel".into(),
                "error".into(),
                "-y".into(),
                "-i".into(),
                source.display().to_string(),
                "-i".into(),
                ru_track.display().to_string(),
                "-map".into(),
                "0:v:0".into(),
                "-map".into(),
                "0:a:0".into(),
                "-map".into(),
                "1:a:0".into(),
                "-c:v".into(),
                "copy".into(),
            ];
            if orig_audio_copy {
                args.extend(["-c:a:0".into(), "copy".into()]);
            } else {
                args.extend(["-c:a:0".into(), "aac".into(), "-b:a:0".into(), "192k".into()]);
            }
            args.extend([
                "-c:a:1".into(),
                "aac".into(),
                "-b:a:1".into(),
                "192k".into(),
                "-metadata:s:a:0".into(),
                "title=Оригинал".into(),
                "-metadata:s:a:1".into(),
                "language=rus".into(),
                "-metadata:s:a:1".into(),
                "title=Русский перевод".into(),
                "-disposition:a:0".into(),
                "default".into(),
                "-disposition:a:1".into(),
                "0".into(),
                "-movflags".into(),
                "+faststart".into(),
                video_out.display().to_string(),
            ]);
            run_capture(&ffmpeg, &args, None, 1800, cancel, None)
        };
        let (mut code, mut text) = build_mux(true, cancel)?;
        if code != 0 {
            log(
                emit,
                "WARN",
                format!(
                    "Копирование оригинальной дорожки не удалось ({}), перекодирую её в AAC…",
                    tail_text(&text, 160)
                ),
            );
            let (code2, text2) = build_mux(false, cancel)?;
            code = code2;
            text = text2;
        }
        if code != 0 {
            return Err(format!(
                "ffmpeg (сборка MP4): {}",
                tail_text(&text, 400)
            ));
        }

        // 10. Опционально: файл с заменённой дорожкой (дубляж)
        if opts.dub_file {
            stage(emit, "Сборка файла-дубляжа…", None, "dub");
            let dub_out = out_dir.join("video.dub.mp4");
            let args: Vec<String> = vec![
                "-hide_banner".into(),
                "-loglevel".into(),
                "error".into(),
                "-y".into(),
                "-i".into(),
                source.display().to_string(),
                "-i".into(),
                ru_track.display().to_string(),
                "-map".into(),
                "0:v:0".into(),
                "-map".into(),
                "1:a:0".into(),
                "-c:v".into(),
                "copy".into(),
                "-c:a".into(),
                "aac".into(),
                "-b:a".into(),
                "192k".into(),
                "-movflags".into(),
                "+faststart".into(),
                dub_out.display().to_string(),
            ];
            let (code, text) = run_capture(&ffmpeg, &args, None, 1800, cancel, None)?;
            if code != 0 {
                log(
                    emit,
                    "WARN",
                    format!("Не удалось собрать файл-дубляж: {}", tail_text(&text, 200)),
                );
            }
        }

        log(emit, "INFO", format!("Готово: {}", video_out.display()));
        Ok(TranslateResult::from_video(&video_out))
    })();

    util::remove_dir_quiet(&tmp);
    if result.is_err() {
        // Не оставляем пустую/недособранную папку перевода после ошибки или отмены.
        util::remove_dir_quiet(&out_dir);
    }
    result
}
