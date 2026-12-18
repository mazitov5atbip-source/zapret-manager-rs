//! Конфигурация приложения (config.json) с атомарным сохранением.

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::lists::{is_core_service_domain, normalize_site};

#[derive(Serialize, Deserialize, Clone, Debug)]
#[serde(default)]
pub struct Settings {
    /// Быстрый поиск: остановиться на первой прошедшей проверку стратегии.
    pub quick_search: bool,
    /// Watchdog: следить за обходом и автоматически восстанавливать.
    pub watchdog_enabled: bool,
    pub check_interval: u64,
    pub fail_threshold: u32,
    pub request_timeout: f32,
    pub bench_wait: f32,
    pub min_success_rate: f32,
    /// Расширенные пробы: Telegram, WhatsApp, Instagram.
    pub extra_services: bool,
    /// Режим YouTube WS: auto/disabled/ws-fake/ws-disorder/ws-disorder2.
    pub youtube_ws: String,
    /// Автозапуск при входе в Windows (Планировщик заданий, HIGHEST).
    pub autostart: bool,
    /// Force TCP: запретить QUIC (UDP 443) политикой браузеров.
    pub force_tcp: bool,
    /// Автообновление zapret при проверке обновлений.
    pub auto_update: bool,
    /// Автооткат zapret, если после обновления нет рабочих стратегий.
    pub auto_rollback: bool,
    /// Добавлять домены rutracker.net/rutracker.org в list-general-user.txt.
    pub rutracker: bool,
    /// Свои сайты для обхода zapret.
    pub custom_sites: Vec<String>,
    /// Сайты, исключённые из обхода (YouTube/Discord запрещены).
    pub excluded_sites: Vec<String>,
    pub log_level: String,
    pub log_keep_days: u64,
    /// Переводчик YouTube: движок ("yandex" — нейроозвучка Яндекса, "whisper" — Whisper + Google).
    pub tr_engine: String,
    /// Переводчик YouTube: модель Whisper ("turbo" / "small").
    pub tr_model: String,
    /// Голос edge-tts (ru-RU-DmitryNeural / ru-RU-SvetlanaNeural).
    pub tr_voice: String,
    /// Дополнительно собирать файл с заменённой русской дорожкой (дубляж).
    pub tr_dub_file: bool,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            quick_search: true,
            watchdog_enabled: true,
            check_interval: 20,
            fail_threshold: 2,
            request_timeout: 4.0,
            bench_wait: 2.5,
            min_success_rate: 0.7,
            extra_services: true,
            youtube_ws: "auto".to_string(),
            autostart: false,
            force_tcp: false,
            auto_update: false,
            auto_rollback: true,
            rutracker: false,
            custom_sites: Vec::new(),
            excluded_sites: Vec::new(),
            log_level: "INFO".to_string(),
            log_keep_days: 14,
            tr_engine: "yandex".to_string(),
            tr_model: "turbo".to_string(),
            tr_voice: crate::tts::DEFAULT_VOICE.to_string(),
            tr_dub_file: false,
        }
    }
}

impl Settings {
    pub fn clamp(&mut self) {
        self.check_interval = self.check_interval.clamp(10, 120);
        self.fail_threshold = self.fail_threshold.clamp(1, 5);
        if !self.request_timeout.is_finite() {
            self.request_timeout = 4.0;
        }
        self.request_timeout = self.request_timeout.clamp(2.0, 10.0);
        if !self.bench_wait.is_finite() {
            self.bench_wait = 2.5;
        }
        self.bench_wait = self.bench_wait.clamp(1.0, 10.0);
        if !self.min_success_rate.is_finite() {
            self.min_success_rate = 0.7;
        }
        self.min_success_rate = self.min_success_rate.clamp(0.0, 1.0);
        let ws = self.youtube_ws.trim().to_lowercase();
        self.youtube_ws = if ["auto", "disabled", "ws-fake", "ws-disorder", "ws-disorder2"]
            .contains(&ws.as_str())
        {
            ws
        } else {
            "auto".to_string()
        };

        let mut custom: Vec<String> = Vec::new();
        for item in &self.custom_sites {
            if let Some(domain) = normalize_site(item) {
                if !custom.contains(&domain) {
                    custom.push(domain);
                }
            }
        }
        let mut excluded: Vec<String> = Vec::new();
        for item in &self.excluded_sites {
            let Some(domain) = normalize_site(item) else {
                continue;
            };
            if is_core_service_domain(&domain) || custom.contains(&domain) || excluded.contains(&domain)
            {
                continue;
            }
            excluded.push(domain);
        }
        self.custom_sites = custom;
        self.excluded_sites = excluded;

        let level = self.log_level.trim().to_uppercase();
        self.log_level = if ["DEBUG", "INFO", "WARN", "ERROR"].contains(&level.as_str()) {
            level
        } else {
            "INFO".to_string()
        };
        self.log_keep_days = self.log_keep_days.clamp(1, 365);
        let engine = self.tr_engine.trim().to_lowercase();
        self.tr_engine = if engine == "whisper" {
            "whisper".to_string()
        } else {
            "yandex".to_string()
        };
        if self.tr_model != "small" {
            self.tr_model = "turbo".to_string();
        }
        if !crate::tts::VOICES.iter().any(|(v, _)| *v == self.tr_voice) {
            self.tr_voice = crate::tts::DEFAULT_VOICE.to_string();
        }
    }
}

#[derive(Serialize, Deserialize, Clone, Debug, Default)]
#[serde(default)]
pub struct Rating {
    pub ok: bool,
    pub success_rate: Option<f64>,
    pub avg_ms: Option<i64>,
    pub score: Option<i64>,
    pub error: String,
    pub tested_at: String,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
#[serde(default)]
pub struct Config {
    pub version: u32,
    pub zapret_root: String,
    pub zapret_version: String,
    pub last_strategy: String,
    pub last_update_check: String,
    pub settings: Settings,
    pub ratings: BTreeMap<String, Rating>,
    /// Последний переведённый ролик (путь к video.mp4) для встроенного плеера.
    pub last_translation: String,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            version: 1,
            zapret_root: String::new(),
            zapret_version: String::new(),
            last_strategy: String::new(),
            last_update_check: String::new(),
            settings: Settings::default(),
            ratings: BTreeMap::new(),
            last_translation: String::new(),
        }
    }
}

impl Config {
    pub fn load(path: &Path) -> Self {
        let mut cfg = Config::default();
        if let Ok(raw) = fs::read_to_string(path) {
            let raw = raw.trim_start_matches('\u{feff}');
            if let Ok(parsed) = serde_json::from_str::<Config>(raw) {
                cfg = parsed;
            }
        }
        cfg.settings.clamp();
        cfg
    }

    /// Загружает свой config.json, а при его отсутствии импортирует настройки,
    /// рейтинги и последнюю стратегию из Python-версии Zapret Manager.
    /// Если config.json уже есть (например, от старой сборки Rust-версии без части
    /// полей), недостающие поля настроек дополняются из Python-конфига.
    /// Возвращает (конфиг, были ли импорт/дополнение).
    pub fn load_or_migrate(path: &Path, legacy_path: &Path) -> (Self, bool) {
        if path.is_file() {
            let mut cfg = Self::load(path);
            if !legacy_path.is_file() {
                return (cfg, false);
            }
            let raw_keys: serde_json::Value = fs::read_to_string(path)
                .ok()
                .and_then(|s| serde_json::from_str(s.trim_start_matches('\u{feff}')).ok())
                .unwrap_or(serde_json::Value::Null);
            let legacy = Self::load(legacy_path);
            let rsettings = raw_keys.get("settings").and_then(|v| v.as_object());
            let has = |k: &str| {
                rsettings
                    .map(|o| o.contains_key(k))
                    .unwrap_or(false)
            };
            let mut changed = false;
            // Поля, появившиеся позже — берём из Python-конфига, если их нет в нашем.
            if !has("custom_sites") && !legacy.settings.custom_sites.is_empty() {
                cfg.settings.custom_sites = legacy.settings.custom_sites.clone();
                changed = true;
            }
            if !has("excluded_sites") && !legacy.settings.excluded_sites.is_empty() {
                cfg.settings.excluded_sites = legacy.settings.excluded_sites.clone();
                changed = true;
            }
            if !has("rutracker") && legacy.settings.rutracker {
                cfg.settings.rutracker = true;
                changed = true;
            }
            if !has("force_tcp") && legacy.settings.force_tcp {
                cfg.settings.force_tcp = true;
                changed = true;
            }
            if !has("auto_update") && legacy.settings.auto_update {
                cfg.settings.auto_update = true;
                changed = true;
            }
            if !has("auto_rollback") && !legacy.settings.auto_rollback {
                cfg.settings.auto_rollback = false;
                changed = true;
            }
            if !has("log_level") && legacy.settings.log_level != "INFO" {
                cfg.settings.log_level = legacy.settings.log_level.clone();
                changed = true;
            }
            if !has("log_keep_days") && legacy.settings.log_keep_days != 14 {
                cfg.settings.log_keep_days = legacy.settings.log_keep_days;
                changed = true;
            }
            let zapret_version_missing = raw_keys
                .get("zapret_version")
                .and_then(|v| v.as_str())
                .map(|s| s.is_empty())
                .unwrap_or(true);
            if zapret_version_missing && !legacy.zapret_version.is_empty() {
                cfg.zapret_version = legacy.zapret_version.clone();
                changed = true;
            }
            let last_check_missing = raw_keys
                .get("last_update_check")
                .and_then(|v| v.as_str())
                .map(|s| s.is_empty())
                .unwrap_or(true);
            if last_check_missing && !legacy.last_update_check.is_empty() {
                cfg.last_update_check = legacy.last_update_check.clone();
                changed = true;
            }
            if changed {
                cfg.settings.clamp();
                cfg.save(path);
            }
            return (cfg, changed);
        }
        if legacy_path.is_file() {
            let cfg = Self::load(legacy_path);
            cfg.save(path);
            return (cfg, true);
        }
        (Self::default(), false)
    }

    pub fn save(&self, path: &Path) {
        let Ok(payload) = serde_json::to_string_pretty(self) else {
            return;
        };
        if let Some(parent) = path.parent() {
            let _ = fs::create_dir_all(parent);
        }
        let tmp = path.with_extension(format!("tmp-{}", std::process::id()));
        if fs::write(&tmp, payload.as_bytes()).is_ok() {
            if fs::rename(&tmp, path).is_ok() {
                return;
            }
            let _ = fs::remove_file(&tmp);
        }
        let _ = fs::write(path, payload.as_bytes());
    }
}
