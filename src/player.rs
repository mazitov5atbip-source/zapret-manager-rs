//! Встроенный видеоплеер: ffmpeg декодирует кадры (rawvideo RGBA) и звук (f32le),
//! egui рисует кадры текстурой, cpal выводит звук (WASAPI). Есть пауза, перемотка,
//! переключение аудиодорожек (оригинал / русский) и субтитры SRT.

use std::collections::VecDeque;
use std::io::Read;
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{sync_channel, Receiver};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;

use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use eframe::egui::{self, Color32};

const CREATE_NO_WINDOW: u32 = 0x0800_0000;
const VW: usize = 960;
const VH: usize = 540;
const VFPS: f64 = 30.0;
const FRAME_BYTES: usize = VW * VH * 4;

// -------------------------------------------------------------------- audio

struct AudioShared {
    buf: Mutex<VecDeque<f32>>,
    playing: AtomicBool,
    clock_frames: AtomicU64,
    eof: AtomicBool,
    gen: AtomicU64,
}

struct AudioOut {
    shared: Arc<AudioShared>,
    _stream: cpal::Stream,
    sample_rate: u32,
    channels: u16,
}

fn fill_generic<T: Copy>(
    data: &mut [T],
    shared: &Arc<AudioShared>,
    channels: usize,
    zero: T,
    conv: impl Fn(f32) -> T,
) {
    let playing = shared.playing.load(Ordering::Relaxed);
    let mut guard = if playing {
        shared.buf.try_lock().ok()
    } else {
        None
    };
    for frame in data.chunks_mut(channels) {
        let mut ok = false;
        if let Some(buf) = guard.as_deref_mut() {
            if buf.len() >= channels {
                for slot in frame.iter_mut() {
                    let value = buf.pop_front().unwrap_or(0.0);
                    *slot = conv(value);
                }
                shared.clock_frames.fetch_add(1, Ordering::Relaxed);
                ok = true;
            }
        }
        if !ok {
            for slot in frame.iter_mut() {
                *slot = zero;
            }
        }
    }
}

fn create_audio() -> Result<AudioOut, String> {
    let host = cpal::default_host();
    let device = host
        .default_output_device()
        .ok_or_else(|| "нет устройства вывода звука".to_string())?;
    let supported = device
        .default_output_config()
        .map_err(|e| format!("аудиоустройство: {}", e))?;
    let sample_format = supported.sample_format();
    let config: cpal::StreamConfig = supported.into();
    let sample_rate = config.sample_rate;
    let channels = config.channels;
    let shared = Arc::new(AudioShared {
        buf: Mutex::new(VecDeque::new()),
        playing: AtomicBool::new(false),
        clock_frames: AtomicU64::new(0),
        eof: AtomicBool::new(false),
        gen: AtomicU64::new(0),
    });
    let err_fn = |err| {
        eprintln!("player audio: {}", err);
    };
    let stream = match sample_format {
        cpal::SampleFormat::F32 => {
            let sh = shared.clone();
            device.build_output_stream(
                config,
                move |data: &mut [f32], _| fill_generic(data, &sh, channels as usize, 0.0, |v| v),
                err_fn,
                None,
            )
        }
        cpal::SampleFormat::I16 => {
            let sh = shared.clone();
            device.build_output_stream(
                config,
                move |data: &mut [i16], _| {
                    fill_generic(data, &sh, channels as usize, 0, |v| {
                        (v.clamp(-1.0, 1.0) * 32767.0) as i16
                    })
                },
                err_fn,
                None,
            )
        }
        cpal::SampleFormat::U16 => {
            let sh = shared.clone();
            device.build_output_stream(
                config,
                move |data: &mut [u16], _| {
                    fill_generic(data, &sh, channels as usize, 32768, |v| {
                        ((v.clamp(-1.0, 1.0) * 0.5 + 0.5) * 65535.0) as u16
                    })
                },
                err_fn,
                None,
            )
        }
        other => return Err(format!("формат аудиовыхода {:?} не поддерживается", other)),
    }
    .map_err(|e| format!("не удалось открыть аудиовыход: {}", e))?;
    stream
        .play()
        .map_err(|e| format!("не удалось запустить аудиовыход: {}", e))?;
    Ok(AudioOut {
        shared,
        _stream: stream,
        sample_rate,
        channels,
    })
}

// ----------------------------------------------------------------------- srt

fn parse_srt_time(text: &str) -> Option<f64> {
    let t = text.split_whitespace().next()?;
    let sep = t.rfind(|c| c == ',' || c == '.')?;
    let (hms, ms) = t.split_at(sep);
    let ms: f64 = ms[1..].parse::<f64>().ok()? / 1000.0;
    let parts: Vec<&str> = hms.split(':').collect();
    if parts.len() != 3 {
        return None;
    }
    let h: f64 = parts[0].parse().ok()?;
    let m: f64 = parts[1].parse().ok()?;
    let s: f64 = parts[2].parse().ok()?;
    Some(h * 3600.0 + m * 60.0 + s + ms)
}

fn parse_srt(path: &Path) -> Vec<(f64, f64, String)> {
    let Ok(raw) = std::fs::read(path) else {
        return Vec::new();
    };
    let text = String::from_utf8_lossy(&raw).replace("\r\n", "\n").replace('\r', "\n");
    let mut cues = Vec::new();
    for block in text.split("\n\n") {
        let lines: Vec<&str> = block
            .lines()
            .map(|l| l.trim_end())
            .filter(|l| !l.is_empty())
            .collect();
        if lines.is_empty() {
            continue;
        }
        let mut idx = 0usize;
        if lines[0].trim().chars().all(|c| c.is_ascii_digit()) {
            idx = 1;
        }
        if idx >= lines.len() {
            continue;
        }
        let Some((a, b)) = lines[idx].split_once("-->") else {
            continue;
        };
        let (Some(start), Some(end)) = (parse_srt_time(a.trim()), parse_srt_time(b.trim())) else {
            continue;
        };
        let body = lines[idx + 1..].join("\n");
        if !body.trim().is_empty() {
            cues.push((start, end, body));
        }
    }
    cues
}

fn fmt_time(sec: f64) -> String {
    let total = sec.max(0.0).floor() as u64;
    let h = total / 3600;
    let m = (total % 3600) / 60;
    let s = total % 60;
    if h > 0 {
        format!("{}:{:02}:{:02}", h, m, s)
    } else {
        format!("{:02}:{:02}", m, s)
    }
}

fn wrap_subtitle(text: &str, max_chars: usize) -> Vec<String> {
    let flat: String = text.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut lines: Vec<String> = Vec::new();
    let mut cur = String::new();
    for word in flat.split(' ') {
        let wlen = word.chars().count();
        let clen = cur.chars().count();
        if !cur.is_empty() && clen + 1 + wlen > max_chars {
            lines.push(std::mem::take(&mut cur));
        }
        if !cur.is_empty() {
            cur.push(' ');
        }
        if wlen > max_chars {
            // очень длинное слово — режем по символам
            let chars: Vec<char> = word.chars().collect();
            for chunk in chars.chunks(max_chars) {
                if !cur.is_empty() {
                    lines.push(std::mem::take(&mut cur));
                }
                lines.push(chunk.iter().collect());
            }
        } else {
            cur.push_str(word);
        }
    }
    if !cur.is_empty() {
        lines.push(cur);
    }
    if lines.is_empty() {
        lines.push(String::new());
    }
    lines
}

// -------------------------------------------------------------------- player

pub struct Player {
    ffmpeg: PathBuf,
    ffprobe: PathBuf,
    audio: AudioOut,
    video_path: Option<PathBuf>,
    duration: f64,
    audio_tracks: usize,
    track: usize,
    clock_base: f64,
    audio_child: Option<Child>,
    video_child: Option<Child>,
    audio_thread: Option<JoinHandle<()>>,
    video_thread: Option<JoinHandle<()>>,
    video_rx: Option<Receiver<(f64, Vec<u8>)>>,
    backlog: VecDeque<(f64, Vec<u8>)>,
    texture: Option<egui::TextureHandle>,
    cues_ru: Vec<(f64, f64, String)>,
    cues_orig: Vec<(f64, f64, String)>,
    subtitles_on: bool,
    last_error: Option<String>,
    seek_drag: Option<f64>,
    frames_shown: u64,
}

fn kill_child(slot: &mut Option<Child>) {
    if let Some(mut child) = slot.take() {
        let _ = child.kill();
        let _ = child.wait();
    }
}

impl Player {
    pub fn new(ffmpeg: PathBuf, ffprobe: PathBuf) -> Result<Self, String> {
        let audio = create_audio()?;
        Ok(Self {
            ffmpeg,
            ffprobe,
            audio,
            video_path: None,
            duration: 0.0,
            audio_tracks: 0,
            track: 0,
            clock_base: 0.0,
            audio_child: None,
            video_child: None,
            audio_thread: None,
            video_thread: None,
            video_rx: None,
            backlog: VecDeque::new(),
            texture: None,
            cues_ru: Vec::new(),
            cues_orig: Vec::new(),
            subtitles_on: true,
            last_error: None,
            seek_drag: None,
            frames_shown: 0,
        })
    }

    /// (текущее время, сколько кадров показано, играет ли, размер очереди кадров)
    pub fn stats(&self) -> (f64, u64, bool, usize) {
        (
            self.current_time(),
            self.frames_shown,
            self.playing(),
            self.backlog.len(),
        )
    }

    pub fn has_video(&self) -> bool {
        self.video_path.is_some()
    }

    pub fn playing(&self) -> bool {
        self.audio.shared.playing.load(Ordering::Relaxed)
    }

    pub fn pause(&mut self) {
        self.audio.shared.playing.store(false, Ordering::SeqCst);
    }

    pub fn current_time(&self) -> f64 {
        let frames = self.audio.shared.clock_frames.load(Ordering::Relaxed);
        let t = self.clock_base + frames as f64 / self.audio.sample_rate as f64;
        t.clamp(0.0, self.duration.max(0.0))
    }

    pub fn stop(&mut self) {
        self.audio.shared.gen.fetch_add(1, Ordering::SeqCst);
        self.audio.shared.playing.store(false, Ordering::SeqCst);
        kill_child(&mut self.audio_child);
        kill_child(&mut self.video_child);
        // Сначала отпускаем приёмник кадров: иначе видеопоток может быть заблокирован на send().
        self.video_rx = None;
        self.backlog.clear();
        if let Some(h) = self.audio_thread.take() {
            let _ = h.join();
        }
        if let Some(h) = self.video_thread.take() {
            let _ = h.join();
        }
        if let Ok(mut buf) = self.audio.shared.buf.lock() {
            buf.clear();
        }
    }

    fn probe_duration(&self, video: &Path) -> f64 {
        let out = Command::new(&self.ffprobe)
            .args([
                "-v",
                "error",
                "-show_entries",
                "format=duration",
                "-of",
                "default=noprint_wrappers=1:nokey=1",
            ])
            .arg(video)
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .creation_flags(CREATE_NO_WINDOW)
            .output();
        match out {
            Ok(o) => String::from_utf8_lossy(&o.stdout)
                .trim()
                .split_whitespace()
                .next()
                .and_then(|s| s.parse::<f64>().ok())
                .unwrap_or(0.0),
            Err(_) => 0.0,
        }
    }

    fn probe_audio_tracks(&self, video: &Path) -> usize {
        let out = Command::new(&self.ffprobe)
            .args([
                "-v",
                "error",
                "-select_streams",
                "a",
                "-show_entries",
                "stream=index",
                "-of",
                "csv=p=0",
            ])
            .arg(video)
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .creation_flags(CREATE_NO_WINDOW)
            .output();
        match out {
            Ok(o) => String::from_utf8_lossy(&o.stdout)
                .lines()
                .filter(|l| !l.trim().is_empty())
                .count(),
            Err(_) => 0,
        }
    }

    /// Загружает видеофайл и (если есть) соседние субтитры `*.ru.srt` / `*.orig.srt`.
    pub fn load(&mut self, ctx: &egui::Context, video: &Path, autoplay: bool) -> Result<(), String> {
        if !video.is_file() {
            return Err(format!("Файл не найден: {}", video.display()));
        }
        self.stop();
        self.last_error = None;
        self.duration = self.probe_duration(video);
        self.audio_tracks = self.probe_audio_tracks(video).max(1);
        self.track = 0;
        self.video_path = Some(video.to_path_buf());
        let stem = video
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("video");
        if let Some(dir) = video.parent() {
            self.cues_ru = parse_srt(&dir.join(format!("{}.ru.srt", stem)));
            self.cues_orig = parse_srt(&dir.join(format!("{}.orig.srt", stem)));
        }
        if self.texture.is_none() {
            let blank = egui::ColorImage::filled([VW, VH], Color32::from_rgb(8, 8, 10));
            self.texture = Some(ctx.load_texture(
                "zm_player_frame",
                blank,
                egui::TextureOptions::LINEAR,
            ));
        }
        self.start_pipeline(0.0)?;
        self.audio.shared.playing.store(autoplay, Ordering::SeqCst);
        Ok(())
    }

    fn start_pipeline(&mut self, pos: f64) -> Result<(), String> {
        let Some(video) = self.video_path.clone() else {
            return Ok(());
        };
        // Останавливаем старые потоки/процессы
        self.audio.shared.gen.fetch_add(1, Ordering::SeqCst);
        self.audio.shared.playing.store(false, Ordering::SeqCst);
        kill_child(&mut self.audio_child);
        kill_child(&mut self.video_child);
        // Приёмник нужно убрать до join: видеопоток может быть заблокирован на send().
        self.video_rx = None;
        self.backlog.clear();
        if let Some(h) = self.audio_thread.take() {
            let _ = h.join();
        }
        if let Some(h) = self.video_thread.take() {
            let _ = h.join();
        }
        if let Ok(mut buf) = self.audio.shared.buf.lock() {
            buf.clear();
        }
        self.audio.shared.eof.store(false, Ordering::SeqCst);
        self.audio.shared.clock_frames.store(0, Ordering::SeqCst);
        self.clock_base = pos;

        let my_gen = self.audio.shared.gen.load(Ordering::SeqCst);
        let sr = self.audio.sample_rate;
        let ch = self.audio.channels;

        // Аудио: ffmpeg → PCM f32le → буфер → cpal
        let mut audio_cmd = Command::new(&self.ffmpeg);
        audio_cmd
            .args([
                "-hide_banner",
                "-loglevel",
                "error",
                "-ss",
                &format!("{:.3}", pos),
                "-i",
            ])
            .arg(&video)
            .args([
                "-map",
                &format!("0:a:{}", self.track),
                "-vn",
                "-f",
                "f32le",
                "-ar",
                &sr.to_string(),
                "-ac",
                &ch.to_string(),
                "pipe:1",
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .creation_flags(CREATE_NO_WINDOW);
        let mut audio_child = audio_cmd
            .spawn()
            .map_err(|e| format!("ffmpeg (аудио): {}", e))?;
        let audio_stdout = audio_child.stdout.take();
        self.audio_child = Some(audio_child);
        let shared = self.audio.shared.clone();
        let ch_usize = ch as usize;
        let max_buf = (sr as usize) * ch_usize * 2; // ~2 секунды
        self.audio_thread = Some(std::thread::spawn(move || {
            let Some(mut stdout) = audio_stdout else {
                return;
            };
            let mut raw = vec![0u8; 16384];
            loop {
                if shared.gen.load(Ordering::Relaxed) != my_gen {
                    break;
                }
                let n = match stdout.read(&mut raw) {
                    Ok(0) | Err(_) => {
                        shared.eof.store(true, Ordering::SeqCst);
                        break;
                    }
                    Ok(n) => n,
                };
                let mut samples: Vec<f32> = Vec::with_capacity(n / 4);
                for chunk in raw[..n].chunks_exact(4) {
                    samples.push(f32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]));
                }
                // Ждём, пока в буфере освободится место (пауза/медленный вывод).
                // Докидываем только то, что помещается в max_buf, и не дублируем сэмплы:
                // иначе при переполнении буфер растёт без ограничения (утечка памяти и
                // «замедление» часов воспроизведения).
                let mut pending: Vec<f32> = samples;
                while !pending.is_empty() {
                    if shared.gen.load(Ordering::Relaxed) != my_gen {
                        return;
                    }
                    let mut done = false;
                    if let Ok(mut buf) = shared.buf.lock() {
                        let space = max_buf.saturating_sub(buf.len());
                        if space > 0 {
                            let take = space.min(pending.len());
                            buf.extend(pending[..take].iter().copied());
                            pending.drain(..take);
                        }
                        done = pending.is_empty();
                    }
                    if done {
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(10));
                }
            }
        }));

        // Видео: ffmpeg → rawvideo RGBA 960x540@30 → канал → UI
        let vf = format!(
            "scale={}:{}:force_original_aspect_ratio=decrease,pad={}:{}:(ow-iw)/2:(oh-ih)/2,fps={}",
            VW, VH, VW, VH, VFPS as u32
        );
        let mut video_cmd = Command::new(&self.ffmpeg);
        video_cmd
            .args([
                "-hide_banner",
                "-loglevel",
                "error",
                "-ss",
                &format!("{:.3}", pos),
                "-i",
            ])
            .arg(&video)
            .args([
                "-map",
                "0:v:0",
                "-an",
                "-sn",
                "-vf",
                &vf,
                "-pix_fmt",
                "rgba",
                "-f",
                "rawvideo",
                "pipe:1",
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .creation_flags(CREATE_NO_WINDOW);
        let mut video_child = video_cmd
            .spawn()
            .map_err(|e| format!("ffmpeg (видео): {}", e))?;
        let video_stdout = video_child.stdout.take();
        self.video_child = Some(video_child);
        let (tx, rx) = sync_channel::<(f64, Vec<u8>)>(4);
        self.video_rx = Some(rx);
        let gen_arc = self.audio.shared.clone();
        let clock_arc = self.audio.shared.clone();
        let sr_f = sr as f64;
        self.video_thread = Some(std::thread::spawn(move || {
            let Some(mut stdout) = video_stdout else {
                return;
            };
            let mut k: u64 = 0;
            loop {
                if gen_arc.gen.load(Ordering::Relaxed) != my_gen {
                    break;
                }
                let mut frame = vec![0u8; FRAME_BYTES];
                if stdout.read_exact(&mut frame).is_err() {
                    break;
                }
                let pts = pos + k as f64 / VFPS;
                k += 1;
                // Притормаживаем декодирование: не убегаем от звука больше чем на ~0.25 с,
                // иначе очередь кадров разрастётся на длинном видео.
                loop {
                    if clock_arc.gen.load(Ordering::Relaxed) != my_gen {
                        return;
                    }
                    let clock = pos
                        + clock_arc.clock_frames.load(Ordering::Relaxed) as f64 / sr_f;
                    if pts <= clock + 0.25 {
                        break;
                    }
                    // Если звук уже закончился, а воспроизведение остановлено на паузе/в конце —
                    // дальше кадры не нужны, выходим (ffmpeg завершится сам).
                    if clock_arc.eof.load(Ordering::Relaxed)
                        && !clock_arc.playing.load(Ordering::Relaxed)
                    {
                        return;
                    }
                    std::thread::sleep(Duration::from_millis(4));
                }
                if tx.send((pts, frame)).is_err() {
                    break;
                }
            }
        }));
        Ok(())
    }

    fn restart_at(&mut self, pos: f64) {
        let was_playing = self.playing();
        let _ = self.start_pipeline(pos);
        self.audio.shared.playing.store(was_playing, Ordering::SeqCst);
    }

    pub fn toggle_play(&mut self) {
        if self.video_path.is_none() {
            return;
        }
        if self.playing() {
            self.audio.shared.playing.store(false, Ordering::SeqCst);
        } else {
            let at_end = self.current_time() >= self.duration - 0.05
                || (self.audio.shared.eof.load(Ordering::Relaxed)
                    && self
                        .audio
                        .shared
                        .buf
                        .lock()
                        .map(|b| b.is_empty())
                        .unwrap_or(true));
            if at_end {
                let _ = self.start_pipeline(0.0);
            }
            self.audio.shared.playing.store(true, Ordering::SeqCst);
        }
    }

    pub fn seek(&mut self, pos: f64) {
        if self.video_path.is_none() {
            return;
        }
        let pos = pos.clamp(0.0, self.duration.max(0.0));
        self.restart_at(pos);
    }

    pub fn set_track(&mut self, track: usize) {
        if self.video_path.is_none() || track >= self.audio_tracks || track == self.track {
            return;
        }
        let pos = self.current_time();
        self.track = track;
        self.restart_at(pos);
        if self.cues_ru.is_empty() && !self.cues_orig.is_empty() {
            // нет русских субтитров — показываем оригинальные
        }
    }

    fn set_frame(&mut self, frame: &[u8]) {
        let image = egui::ColorImage::from_rgba_unmultiplied([VW, VH], frame);
        if let Some(tex) = self.texture.as_mut() {
            tex.set(image, egui::TextureOptions::LINEAR);
        }
        self.frames_shown += 1;
    }

    /// Вызывать каждый кадр перед отрисовкой: подтягивает новые кадры и синхронизирует их со звуком.
    pub fn update(&mut self) {
        if self.video_path.is_none() {
            return;
        }
        if let Some(rx) = self.video_rx.as_ref() {
            while let Ok(item) = rx.try_recv() {
                self.backlog.push_back(item);
            }
        }
        let playing = self.playing();
        if playing {
            let clock = self.current_time();
            // Берём самый свежий кадр, время которого уже наступило.
            let mut latest: Option<Vec<u8>> = None;
            while let Some(front) = self.backlog.front() {
                if front.0 <= clock + 0.045 {
                    let (_, frame) = self.backlog.pop_front().unwrap();
                    latest = Some(frame);
                } else {
                    break;
                }
            }
            if let Some(frame) = latest {
                self.set_frame(&frame);
            }
            // Конец воспроизведения
            let buf_empty = self
                .audio
                .shared
                .buf
                .lock()
                .map(|b| b.len() < self.audio.channels as usize)
                .unwrap_or(true);
            if clock >= self.duration - 0.01
                || (self.audio.shared.eof.load(Ordering::Relaxed) && buf_empty && clock > 0.1)
            {
                // Останавливаем воспроизведение и сразу завершаем процессы/потоки ffmpeg,
                // чтобы после конца ролика не оставалось «висящих» ffmpeg.exe.
                // Позиция (clock_base + clock_frames) сохраняется, повторный «Играть» начнёт с нуля.
                self.stop();
            }
        } else if self.backlog.is_empty() {
            // пауза: кадр не меняем
        } else {
            // После старта/перемотки в паузе показываем первый кадр.
            let clock = self.current_time();
            while let Some(front) = self.backlog.front() {
                if front.0 <= clock + 0.045 {
                    let (_, frame) = self.backlog.pop_front().unwrap();
                    self.set_frame(&frame);
                } else {
                    break;
                }
            }
        }
    }

    fn draw_subtitle(&self, painter: &egui::Painter, rect: egui::Rect, fullscreen: bool) {
        if !self.subtitles_on {
            return;
        }
        let t = self.current_time();
        let cues = if self.track == 1 || self.cues_orig.is_empty() {
            &self.cues_ru
        } else {
            &self.cues_orig
        };
        let Some((_, _, text)) = cues.iter().find(|(s, e, _)| t >= *s && t <= *e + 0.25) else {
            return;
        };
        // В полноэкранном режиме субтитры масштабируются под размер экрана.
        let base = if fullscreen {
            (rect.height() * 0.048).clamp(24.0, 46.0)
        } else {
            21.0
        };
        let line_h = base * 1.28;
        let bottom_gap = if fullscreen { base * 0.65 } else { 14.0 };
        let lines = wrap_subtitle(text, if fullscreen { 62 } else { 56 });
        let show: Vec<&String> = lines.iter().rev().take(3).collect();
        for (idx, line) in show.iter().enumerate() {
            let pos = egui::pos2(
                rect.center().x,
                rect.bottom() - bottom_gap - idx as f32 * line_h,
            );
            let off = (base * 0.07).max(1.2);
            let shadow = egui::pos2(pos.x + off, pos.y + off);
            painter.text(
                shadow,
                egui::Align2::CENTER_BOTTOM,
                line.as_str(),
                egui::FontId::proportional(base),
                Color32::from_black_alpha(220),
            );
            painter.text(
                pos,
                egui::Align2::CENTER_BOTTOM,
                line.as_str(),
                egui::FontId::proportional(base),
                Color32::WHITE,
            );
        }
    }

    fn paint_frame(&self, painter: &egui::Painter, rect: egui::Rect, fullscreen: bool) {
        painter.rect_filled(
            rect,
            if fullscreen { 0.0 } else { 4.0 },
            Color32::from_rgb(8, 8, 10),
        );
        if let Some(tex) = self.texture.as_ref() {
            painter.image(
                tex.id(),
                rect,
                egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0)),
                Color32::WHITE,
            );
        }
        self.draw_subtitle(painter, rect, fullscreen);
    }

    fn controls_ui(&mut self, ui: &mut egui::Ui, fullscreen: bool) -> ControlEvent {
        let cur = self.current_time();
        let dur = self.duration.max(0.01);
        let mut ev = ControlEvent::default();
        ui.horizontal_wrapped(|ui| {
            let play_label = if self.playing() { "Пауза" } else { "Играть" };
            if ui
                .button(egui::RichText::new(play_label).strong())
                .clicked()
            {
                ev.toggle = true;
            }
            ui.label(format!("{} / {}", fmt_time(cur), fmt_time(self.duration)));
            let mut val = self.seek_drag.unwrap_or(cur).clamp(0.0, dur);
            let max_slider = if fullscreen { 900.0 } else { 340.0 };
            let slider_width = (ui.available_width() - 300.0).clamp(120.0, max_slider);
            let slider = ui.add_sized(
                [slider_width, 18.0],
                egui::Slider::new(&mut val, 0.0..=dur).show_value(false),
            );
            if slider.dragged() || slider.changed() {
                self.seek_drag = Some(val);
            }
            if slider.drag_stopped() {
                if let Some(pos) = self.seek_drag.take() {
                    ev.seek = Some(pos);
                }
            }
            if ui.button("-10 с").clicked() {
                ev.seek = Some((cur - 10.0).max(0.0));
            }
            if ui.button("+10 с").clicked() {
                ev.seek = Some((cur + 10.0).min(self.duration));
            }
            ui.separator();
            if self.audio_tracks >= 2 {
                ui.label("Дорожка:");
                if ui.selectable_label(self.track == 0, "Оригинал").clicked() {
                    ev.track = Some(0);
                }
                if ui.selectable_label(self.track == 1, "Русский").clicked() {
                    ev.track = Some(1);
                }
            } else {
                ui.label(
                    egui::RichText::new(if self.track == 0 {
                        "Оригинал (одна дорожка)"
                    } else {
                        "Русский"
                    })
                    .weak(),
                );
            }
            ui.checkbox(&mut self.subtitles_on, "Субтитры");
            if fullscreen {
                if ui
                    .button("Свернуть")
                    .on_hover_text("Выйти из полноэкранного режима (Esc)")
                    .clicked()
                {
                    ev.fullscreen = true;
                }
            } else if ui
                .button("На весь экран")
                .on_hover_text("Полноэкранный режим (F11, выход — Esc)")
                .clicked()
            {
                ev.fullscreen = true;
            }
        });
        ev
    }

    fn apply_controls(&mut self, ev: &ControlEvent) {
        if ev.toggle {
            self.toggle_play();
        }
        if let Some(pos) = ev.seek {
            self.seek(pos);
        }
        if let Some(track) = ev.track {
            self.set_track(track);
        }
    }

    /// Рисует видео, субтитры и элементы управления в окне переводчика.
    /// Возвращает true, если нажата кнопка «На весь экран».
    pub fn ui(&mut self, ui: &mut egui::Ui) -> bool {
        if self.video_path.is_none() {
            ui.add_space(6.0);
            ui.label(
                egui::RichText::new(
                    "Видео появится здесь после перевода. Вставьте ссылку на YouTube и нажмите «Перевести».",
                )
                .weak(),
            );
            return false;
        }
        let avail = ui.available_width();
        let w = avail.clamp(320.0, 960.0);
        let h = w * (VH as f32) / (VW as f32);
        let (rect, resp) = ui.allocate_exact_size(egui::vec2(w, h), egui::Sense::click());
        let painter = ui.painter_at(rect);
        self.paint_frame(&painter, rect, false);
        if resp.clicked() {
            self.toggle_play();
        }

        if let Some(err) = &self.last_error {
            ui.colored_label(Color32::from_rgb(215, 70, 70), err);
        }

        ui.add_space(4.0);
        let ev = self.controls_ui(ui, false);
        self.apply_controls(&ev);
        ev.fullscreen
    }

    /// Полноэкранный режим: плеер занимает всё окно (само окно переводится в borderless
    /// fullscreen в ManagerApp). Возвращает true, если пора выйти (Esc/кнопка «Свернуть»).
    pub fn fullscreen_ui(&mut self, ui: &mut egui::Ui) -> bool {
        if self.video_path.is_none() {
            return true;
        }
        let mut exit = false;
        egui::Panel::top("player_fs_top")
            .frame(egui::Frame::NONE.fill(Color32::from_black_alpha(120)))
            .show(ui, |ui| {
                ui.add_space(2.0);
                ui.horizontal(|ui| {
                    ui.label(
                        egui::RichText::new("Полноэкранный просмотр")
                            .weak()
                            .size(12.0),
                    );
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if ui
                            .button("Выйти (Esc)")
                            .on_hover_text("Вернуться в окно переводчика")
                            .clicked()
                        {
                            exit = true;
                        }
                    });
                });
                ui.add_space(2.0);
            });
        egui::Panel::bottom("player_fs_controls")
            .frame(egui::Frame::NONE.fill(Color32::from_rgb(14, 14, 18)))
            .show(ui, |ui| {
                ui.add_space(3.0);
                let ev = self.controls_ui(ui, true);
                self.apply_controls(&ev);
                if ev.fullscreen {
                    exit = true;
                }
                if let Some(err) = &self.last_error {
                    ui.colored_label(Color32::from_rgb(215, 70, 70), err);
                }
                ui.add_space(3.0);
            });
        egui::CentralPanel::default()
            .frame(egui::Frame::NONE.fill(Color32::BLACK))
            .show(ui, |ui| {
                let area = ui.max_rect();
                let aspect = VW as f32 / VH as f32;
                let mut w = area.width();
                let mut h = w / aspect;
                if h > area.height() {
                    h = area.height();
                    w = h * aspect;
                }
                let rect = egui::Rect::from_center_size(area.center(), egui::vec2(w, h));
                let resp = ui.allocate_rect(rect, egui::Sense::click());
                let painter = ui.painter_at(rect);
                self.paint_frame(&painter, rect, true);
                if resp.clicked() {
                    self.toggle_play();
                }
            });
        exit
    }
}

#[derive(Default)]
struct ControlEvent {
    toggle: bool,
    seek: Option<f64>,
    track: Option<usize>,
    fullscreen: bool,
}

impl Drop for Player {
    fn drop(&mut self) {
        self.stop();
    }
}
