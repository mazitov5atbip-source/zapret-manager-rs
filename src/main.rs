#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]
#![allow(dead_code)]

mod autostart;
mod bcu;
mod config;
mod controller;
mod diag;
mod discord;
mod lists;
mod net;
mod paths;
mod player;
mod probes;
mod quic;
mod selfupdate;
mod strategies;
mod translator;
mod tts;
mod tts_drm;
mod ui;
mod updater;
mod util;
mod winws;
mod yandex;
mod youtube;

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::channel;
use std::sync::{Arc, Mutex};

use eframe::egui;

use crate::translator::TranslateOptions;

fn print_help() {
    println!(
        "Zapret Manager RS {} — менеджер стратегий zapret (Rust, один exe)\n\n\
Использование:\n  \
  ZapretManagerRS.exe                 запустить GUI (нужны права администратора)\n  \
  --list                              показать найденные стратегии general*.bat\n  \
  --dump-json                         выгрузить разобранные стратегии в JSON\n  \
  --probe [quick]                     выполнить сетевые пробы (без запуска winws)\n  \
  --check-updates                     проверить обновления zapret и менеджера\n  \
  --apply-lists                       применить свои адреса/исключения/rutracker из config.json\n  \
  --diag [path.zip]                   собрать диагностический архив\n  \
  --bcu-check | --bcu-info            релиз BCU на GitHub / установленный BCU\n  \
  --discord-info                      найти установленный Discord\n  \
  --autostart-status | -on | -off     задача автозапуска в Планировщике\n  \
  --version | --help\n\n\
Переменная ZAPRET_ROOT задаёт папку zapret вручную.\n\
Данные: %LOCALAPPDATA%\\ZapretManagerRS (или рядом с exe при portable.flag).",
        paths::APP_VERSION
    );
}

fn find_root_for_cli() -> Option<PathBuf> {
    if let Ok(root) = std::env::var("ZAPRET_ROOT") {
        if !root.trim().is_empty() {
            if let Some(found) = paths::resolve_root(std::path::Path::new(root.trim())) {
                return Some(found);
            }
        }
    }
    let cfg = config::Config::load(&paths::data_dir().join("config.json"));
    let configured = if cfg.zapret_root.is_empty() {
        None
    } else {
        Some(cfg.zapret_root.as_str())
    };
    paths::find_zapret_root(configured)
}

fn cmd_list(json: bool) {
    let Some(root) = find_root_for_cli() else {
        eprintln!("Папка zapret не найдена");
        std::process::exit(2);
    };
    let (strategies, warnings) = strategies::scan_strategies(&root);
    if json {
        let items: Vec<serde_json::Value> = strategies
            .iter()
            .map(|s| {
                serde_json::json!({
                    "name": s.name,
                    "key": s.key,
                    "source": s.source.display().to_string(),
                    "args": s.args,
                    "exe_name": s.exe_name,
                    "warnings": s.warnings,
                    "validation_errors": s.validation_errors,
                    "valid": s.valid(),
                })
            })
            .collect();
        let payload = serde_json::json!({
            "root": root.display().to_string(),
            "strategies": items,
            "warnings": warnings,
        });
        println!("{}", serde_json::to_string_pretty(&payload).unwrap_or_default());
    } else {
        println!("Папка zapret: {}", root.display());
        println!(
            "Найдено стратегий: {} (валидных: {})",
            strategies.len(),
            strategies.iter().filter(|s| s.valid()).count()
        );
        for s in &strategies {
            let err = if s.valid() {
                String::new()
            } else {
                format!(" [невалидна: {}]", s.validation_errors.join(", "))
            };
            println!("- {} ({}){}", s.key, s.exe_name, err);
        }
        for w in &warnings {
            println!("! {}", w);
        }
    }
}

fn cmd_probe(quick: bool) {
    let root = find_root_for_cli();
    println!(
        "Папка zapret: {}",
        root.as_ref()
            .map(|p| p.display().to_string())
            .unwrap_or_else(|| "(не найдена)".to_string())
    );
    let started = std::time::Instant::now();
    let base = probes::base_internet_ok(2.0, 0.0);
    println!("Базовый интернет: {}", if base { "OK" } else { "НЕТ" });
    let report = probes::check_targets(root.as_deref(), 4.0, !quick, true);
    for r in &report.results {
        println!(
            "{:4} {:22} {:>7} {:>5}  {}{}",
            if r.ok { "OK" } else { "FAIL" },
            r.name,
            r.ms.map(|v| format!("{}мс", v)).unwrap_or_else(|| "-".into()),
            r.status.map(|c| c.to_string()).unwrap_or_else(|| "-".into()),
            r.url,
            if r.error.is_empty() {
                String::new()
            } else {
                format!("  — {}", r.error)
            }
        );
    }
    println!(
        "Итого: {} | score {} | critical_ok {} | ok(0.7) {} | {:.1} c",
        report.summary(),
        report.score(),
        report.critical_ok(),
        report.ok(0.7),
        started.elapsed().as_secs_f32()
    );
    println!("Нет сервисов: {:?}", report.missing_services());
}

fn cmd_check_updates() {
    let cfg = config::Config::load(&paths::data_dir().join("config.json"));
    let root = find_root_for_cli();
    let local = if !cfg.zapret_version.is_empty() {
        cfg.zapret_version.clone()
    } else {
        root.as_ref()
            .map(|r| updater::detect_local_version(r))
            .unwrap_or_default()
    };
    println!("Установлен zapret: {}", if local.is_empty() { "—" } else { &local });
    match updater::fetch_latest() {
        Ok(rel) => {
            println!(
                "GitHub zapret: {} (новее: {}) zip={} size={}",
                rel.tag,
                updater::is_newer(&rel.tag, &local),
                rel.zip_url,
                rel.size
            );
        }
        Err(e) => println!("GitHub zapret: ошибка: {}", e),
    }
    println!("Менеджер: v{}", paths::APP_VERSION);
    match selfupdate::fetch_latest() {
        Ok(rel) => println!(
            "GitHub менеджер: {} (новее: {}) asset={}",
            rel.tag,
            updater::is_newer(&rel.tag, paths::APP_VERSION),
            rel.asset_url
        ),
        Err(e) => println!("GitHub менеджер: {}", e),
    }
}

fn cmd_apply_lists() {
    let Some(root) = find_root_for_cli() else {
        eprintln!("Папка zapret не найдена");
        std::process::exit(2);
    };
    let cfg = config::Config::load(&paths::data_dir().join("config.json"));
    let s = &cfg.settings;
    println!("Папка zapret: {}", root.display());
    println!(
        "custom_sites ({}): {:?}",
        s.custom_sites.len(),
        s.custom_sites
    );
    println!(
        "excluded_sites ({}): {:?}",
        s.excluded_sites.len(),
        s.excluded_sites
    );
    println!("rutracker={} extra_services={}", s.rutracker, s.extra_services);
    if let Some(m) = strategies::set_youtube_ws(&root, &s.youtube_ws) {
        println!("YouTube WS: {}", m);
    }
    if s.extra_services {
        if let Some(m) = lists::ensure_service_domains(&root) {
            println!("{}", m);
        }
    }
    if let Some(m) = lists::ensure_exclude_domains(&root) {
        println!("{}", m);
    }
    if let Some(m) = lists::set_rutracker(&root, s.rutracker) {
        println!("{}", m);
    }
    if let Some(m) = lists::set_custom_sites(&root, &s.custom_sites) {
        println!("{}", m);
    }
    if let Some(m) = lists::set_excluded_sites(&root, &s.excluded_sites) {
        println!("{}", m);
    }
    if let Some(m) = lists::strip_core_exclusions(&root) {
        println!("{}", m);
    }
    for w in lists::build_warnings(&root) {
        println!("WARN: {}", w);
    }
    println!("Готово");
}

fn cmd_lists_selftest(root: &str) {
    let root = PathBuf::from(root);
    println!("root: {}", root.display());
    let inputs = [
        "example.com",
        "https://Example.com/path",
        "www.foo.ru",
        "sub.bar.org",
        "http://user:pass@host.ru:8080/x",
        "localhost",
        "1.2.3.4",
        "москва.рф",
        "bad_site.com",
        "-bad.com",
        "a.b.c.d.ru",
        "^example.com",
        "example.com.",
        "https://youtu.be/abc",
    ];
    for input in inputs {
        println!("norm {:?} => {:?}", input, lists::normalize_site(input));
    }
    let steps: Vec<Option<String>> = vec![
        lists::ensure_service_domains(&root),
        lists::ensure_exclude_domains(&root),
        lists::set_rutracker(&root, true),
        lists::set_custom_sites(
            &root,
            &[
                "https://Example.com/path".to_string(),
                "www.foo.ru".to_string(),
                "sub.bar.org".to_string(),
                "example.com".to_string(),
                "некорректный".to_string(),
            ],
        ),
        lists::set_excluded_sites(
            &root,
            &[
                "youtube.com".to_string(),
                "discord.com".to_string(),
                "bad-site.net".to_string(),
                "foo.ru".to_string(),
                "bad-site.net".to_string(),
            ],
        ),
        lists::set_excluded_sites(
            &root,
            &["youtube.com".to_string(), "bad-site.net".to_string()],
        ),
        lists::set_rutracker(&root, false),
        lists::set_custom_sites(&root, &[]),
        lists::set_excluded_sites(&root, &[]),
        lists::strip_core_exclusions(&root),
        lists::set_rutracker(&root, true),
        lists::set_custom_sites(
            &root,
            &[
                "bagg102.ru".to_string(),
                "https://rdp-onedash.ru/test".to_string(),
            ],
        ),
    ];
    for (i, m) in steps.iter().enumerate() {
        println!("step {}: {:?}", i + 1, m);
    }
}

fn cmd_diag(dest: Option<&str>) {
    let cfg = config::Config::load(&paths::data_dir().join("config.json"));
    let root = find_root_for_cli();
    let strategies = root
        .as_ref()
        .map(|r| strategies::scan_strategies(r).0)
        .unwrap_or_default();
    let destination = match dest {
        Some(d) => PathBuf::from(d),
        None => paths::exports_dir().join(format!(
            "ZapretManager-RS-diagnostics-{}.zip",
            util::now_stamp()
        )),
    };
    let version = if cfg.zapret_version.is_empty() {
        root.as_ref()
            .map(|r| updater::detect_local_version(r))
            .unwrap_or_default()
    } else {
        cfg.zapret_version.clone()
    };
    let notes = vec![
        "режим: CLI --diag".to_string(),
        format!("custom_sites: {}", cfg.settings.custom_sites.len()),
        format!("excluded_sites: {}", cfg.settings.excluded_sites.len()),
    ];
    match diag::build_diagnostics(
        &destination,
        &cfg,
        root.as_deref(),
        &strategies,
        &version,
        &notes,
    ) {
        Ok(()) => println!("Диагностика сохранена: {}", destination.display()),
        Err(e) => {
            eprintln!("Диагностика: ошибка: {}", e);
            std::process::exit(1);
        }
    }
}

fn cmd_bcu_check() {
    let release = bcu::fetch_portable();
    println!(
        "BCU на GitHub: tag={} asset={} size={} ({:.1} МБ) digest={}",
        release.tag,
        release.asset_name,
        release.size,
        release.size as f64 / 1048576.0,
        release.digest
    );
    println!("url: {}", release.url);
    println!(
        "установлен: {:?}, версия: {}",
        bcu::find_executable(),
        bcu::installed_version()
    );
}

fn cmd_bcu_install() {
    let release = bcu::fetch_portable();
    println!(
        "BCU: скачивание {} ({}, {:.1} МБ)…",
        release.tag,
        release.asset_name,
        release.size as f64 / 1048576.0
    );
    let release_size = release.size;
    let mut last_printed = 0u64;
    let mut progress = |received: u64, total: u64| -> bool {
        let pct = if total > 0 {
            received * 100 / total
        } else {
            received * 100 / release_size.max(1)
        };
        if pct >= last_printed + 10 {
            last_printed = (pct / 10) * 10;
            println!("  {:>3}%  {:.1} МБ", pct.min(100), received as f64 / 1048576.0);
        }
        true
    };
    let started = std::time::Instant::now();
    match bcu::install(Some(release), &mut progress) {
        Ok((target, tag, details)) => {
            println!(
                "BCU установлен: {} -> {} ({:.0} c, {})",
                tag,
                target.display(),
                started.elapsed().as_secs_f32(),
                details
            );
            println!(
                "exe: {:?}, версия: {}",
                bcu::find_executable(),
                bcu::installed_version()
            );
        }
        Err(e) => {
            eprintln!("BCU: ошибка: {}", e);
            std::process::exit(1);
        }
    }
}

fn cmd_bcu_remove() {
    let removed = bcu::remove();
    println!("BCU удалён: {:?}", removed);
}

fn cmd_bcu_info() {
    println!("BCU exe: {:?}", bcu::find_executable());
    println!("BCU version: {}", bcu::installed_version());
    println!("Discord exe: {:?}", discord::find_executable());
    println!("Discord version: {}", discord::installed_version());
}

fn cmd_autostart(action: &str) {
    match action {
        "on" => {
            let (ok, msg) = autostart::enable();
            println!("autostart on: ok={} {}", ok, msg);
            println!("проверка: enabled={} current={}", autostart::is_enabled(), autostart::is_current());
        }
        "off" => {
            let (ok, msg) = autostart::disable();
            println!("autostart off: ok={} {}", ok, msg);
            println!("проверка: enabled={}", autostart::is_enabled());
        }
        _ => {
            println!(
                "autostart: enabled={} current={}",
                autostart::is_enabled(),
                autostart::is_current()
            );
        }
    }
}

fn cmd_tts_test(out: &str, rest: &[String]) {
    let mut voice = tts::DEFAULT_VOICE.to_string();
    let mut text_start = 0usize;
    if let Some(first) = rest.first() {
        if first.starts_with("ru-RU-") {
            voice = first.clone();
            text_start = 1;
        }
    }
    let text = rest[text_start..].join(" ");
    if text.trim().is_empty() {
        eprintln!("Использование: --tts-test <out.mp3> [ru-RU-Voice] <текст>");
        std::process::exit(2);
    }
    let started = std::time::Instant::now();
    match tts::synthesize(&text, &voice, 0, 0, 0, 45) {
        Ok(bytes) => {
            if let Err(e) = std::fs::write(out, &bytes) {
                eprintln!("Не удалось записать {}: {}", out, e);
                std::process::exit(1);
            }
            println!(
                "TTS OK: {} байт, голос {}, {:.1} с -> {}",
                bytes.len(),
                voice,
                started.elapsed().as_secs_f32(),
                out
            );
        }
        Err(e) => {
            eprintln!("TTS ошибка: {}", e);
            std::process::exit(1);
        }
    }
}

fn cmd_translate(args: &[String]) {
    let Some(url) = args.first() else {
        eprintln!(
            "Использование: --translate <url> [yandex|whisper] [turbo|small] [male|female] [dub]"
        );
        std::process::exit(2);
    };
    let mut options = TranslateOptions::default();
    let mut engine_explicit = false;
    for arg in &args[1..] {
        match arg.as_str() {
            "yandex" => {
                options.engine = "yandex".to_string();
                engine_explicit = true;
            }
            "whisper" => {
                options.engine = "whisper".to_string();
                engine_explicit = true;
            }
            "small" => {
                options.model = "small".to_string();
                if !engine_explicit {
                    options.engine = "whisper".to_string();
                }
            }
            "turbo" => {
                options.model = "turbo".to_string();
                if !engine_explicit {
                    options.engine = "whisper".to_string();
                }
            }
            "male" => {
                options.voice = "ru-RU-DmitryNeural".to_string();
                if !engine_explicit {
                    options.engine = "whisper".to_string();
                }
            }
            "female" => {
                options.voice = "ru-RU-SvetlanaNeural".to_string();
                if !engine_explicit {
                    options.engine = "whisper".to_string();
                }
            }
            "dub" => options.dub_file = true,
            other => eprintln!("Неизвестный параметр: {}", other),
        }
    }
    println!(
        "Перевод: {} (движок {}, модель {}, голос {}, дубляж {})",
        url, options.engine, options.model, options.voice, options.dub_file
    );
    let started = std::time::Instant::now();
    let mut last_stage = String::new();
    let mut last_bucket = -1i32;
    let mut emit = |ev: translator::TransEvent| match ev {
        translator::TransEvent::Log(level, msg) => {
            println!("[{}] {}", level, msg);
        }
        translator::TransEvent::Stage { name, frac, detail } => {
            let bucket = frac.map(|f| (f * 20.0) as i32).unwrap_or(-1);
            if last_stage != name || bucket != last_bucket {
                last_stage = name.to_string();
                last_bucket = bucket;
                let pct = frac.map(|f| format!(" {:>3.0}%", f * 100.0)).unwrap_or_default();
                println!("  … {}{} ({})", name, pct, detail);
            }
        }
    };
    let cancel = || false;
    match translator::translate_url(url, &options, &mut emit, &cancel) {
        Ok(res) => {
            println!(
                "ГОТОВО за {:.0} с: {}",
                started.elapsed().as_secs_f32(),
                res.video
            );
            println!("  субтитры RU: {}", res.srt_ru);
            println!("  субтитры ORIG: {}", res.srt_orig);
            if let Some(dub) = &res.dub {
                println!("  дубляж: {}", dub);
            }
        }
        Err(e) => {
            eprintln!("ОШИБКА: {}", e);
            std::process::exit(1);
        }
    }
}

fn cmd_player_test(file: &str, secs: f32) {
    let ctx = egui::Context::default();
    let mut player = match crate::player::Player::new(
        crate::translator::ffmpeg_path(),
        crate::translator::ffprobe_path(),
    ) {
        Ok(p) => p,
        Err(e) => {
            eprintln!("player: {}", e);
            std::process::exit(1);
        }
    };
    if let Err(e) = player.load(&ctx, std::path::Path::new(file), true) {
        eprintln!("player load: {}", e);
        std::process::exit(1);
    }
    let started = std::time::Instant::now();
    let mut printed = 0;
    while started.elapsed().as_secs_f32() < secs {
        player.update();
        std::thread::sleep(std::time::Duration::from_millis(16));
        let (t, frames, playing, backlog) = player.stats();
        if t as i32 / 2 > printed {
            printed = t as i32 / 2;
            println!(
                "  t={:.2}s frames={} playing={} backlog={}",
                t, frames, playing, backlog
            );
        }
    }
    let (t, frames, playing, backlog) = player.stats();
    println!(
        "play: t={:.2}s frames={} playing={} backlog={}",
        t, frames, playing, backlog
    );
    player.pause();
    let t1 = player.stats().0;
    std::thread::sleep(std::time::Duration::from_millis(500));
    player.update();
    let t2 = player.stats().0;
    println!("pause check: t1={:.2} t2={:.2} (должны совпасть)", t1, t2);
    player.seek(8.0);
    player.toggle_play();
    std::thread::sleep(std::time::Duration::from_millis(1200));
    player.update();
    let (t3, f3, _, _) = player.stats();
    println!("after seek(8.0)+play: t={:.2} frames={}", t3, f3);
    if let Some(track) = Some(1usize) {
        player.set_track(track);
    }
    std::thread::sleep(std::time::Duration::from_millis(1200));
    player.update();
    let (t4, f4, p4, _) = player.stats();
    println!("after switch to track 1: t={:.2} frames={} playing={}", t4, f4, p4);
    player.stop();
}

fn run_gui() {
    if !paths::is_admin() {
        if paths::relaunch_as_admin() {
            return;
        }
        paths::message_box(
            "Не удалось получить права администратора.\nЗапустите программу от имени администратора.",
            true,
        );
        return;
    }
    let Some(_instance) = paths::SingleInstance::acquire() else {
        paths::message_box("Zapret Manager RS уже запущен (ищите иконку в трее).", false);
        return;
    };

    let data_dir = paths::data_dir();
    let logs_dir = paths::logs_dir();
    let config_path = data_dir.join("config.json");
    let config = config::Config::load(&config_path);

    let state = Arc::new(Mutex::new(controller::UiState::new(&config)));
    let quit = Arc::new(AtomicBool::new(false));
    let (tx, rx) = channel::<controller::Cmd>();
    let handle = controller::spawn(
        state.clone(),
        rx,
        config_path.clone(),
        logs_dir.clone(),
        quit.clone(),
    );

    let app_state = state.clone();
    let app_tx = tx.clone();
    let app_quit = quit.clone();
    let mut viewport = egui::ViewportBuilder::default()
        .with_inner_size([1180.0, 800.0])
        .with_min_inner_size([960.0, 620.0])
        .with_title(format!("Zapret Manager RS v{}", paths::APP_VERSION));
    if let Some(icon) = ui::window_icon() {
        viewport = viewport.with_icon(icon);
    }
    let options = eframe::NativeOptions {
        viewport,
        ..Default::default()
    };
    let result = eframe::run_native(
        "Zapret Manager RS",
        options,
        Box::new(move |cc| {
            Ok(Box::new(ui::ManagerApp::new(
                cc, app_state, app_tx, app_quit,
            )))
        }),
    );

    quit.store(true, Ordering::SeqCst);
    let _ = tx.send(controller::Cmd::Quit);
    let _ = handle.join();
    if let Err(err) = result {
        paths::message_box(
            &format!("Не удалось запустить интерфейс: {}", err),
            true,
        );
    }
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.first().map(|s| s.as_str()) {
        Some("--version") | Some("-V") => {
            println!("Zapret Manager RS {}", paths::APP_VERSION);
        }
        Some("--help") | Some("-h") => print_help(),
        Some("--list") => cmd_list(false),
        Some("--dump-json") => cmd_list(true),
        Some("--probe") => cmd_probe(args.get(1).map(|s| s.as_str()) == Some("quick")),
        Some("--check-updates") => cmd_check_updates(),
        Some("--apply-lists") => cmd_apply_lists(),
        Some("--diag") => cmd_diag(args.get(1).map(|s| s.as_str())),
        Some("--lists-selftest") => {
            if let Some(root) = args.get(1) {
                cmd_lists_selftest(root);
            }
        }
        Some("--bcu-check") => cmd_bcu_check(),
        Some("--bcu-install") => cmd_bcu_install(),
        Some("--bcu-remove") => cmd_bcu_remove(),
        Some("--bcu-info") => cmd_bcu_info(),
        Some("--discord-info") => cmd_bcu_info(),
        Some("--autostart-status") => cmd_autostart("status"),
        Some("--autostart-on") => cmd_autostart("on"),
        Some("--autostart-off") => cmd_autostart("off"),
        Some("--tts-test") => {
            if let Some(out) = args.get(1) {
                cmd_tts_test(out, &args[2..]);
            } else {
                eprintln!("Использование: --tts-test <out.mp3> [ru-RU-Voice] <текст>");
            }
        }
        Some("--translate") => cmd_translate(&args[1..]),
        Some("--player-test") => {
            if let Some(file) = args.get(1) {
                let secs = args.get(2).and_then(|s| s.parse::<f32>().ok()).unwrap_or(4.0);
                cmd_player_test(file, secs);
            } else {
                eprintln!("Использование: --player-test <video.mp4> [секунды]");
            }
        }
        _ => run_gui(),
    }
}
