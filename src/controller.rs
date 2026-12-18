//! Фоновый контроллер: перебор стратегий, watchdog, списки, обновления, BCU, Discord, логи.

use std::collections::BTreeMap;
use std::fs::{File, OpenOptions};
use std::io::Write;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::sync::{Arc, Mutex};
use std::thread::sleep;
use std::time::{Duration, Instant, SystemTime};

use chrono::Local;

use crate::config::{Config, Rating, Settings};
use crate::paths;
use crate::probes::{self, Report};
use crate::strategies::{self, Strategy};
use crate::translator::{self, TransEvent, TranslateOptions, TranslateProgress, TranslateResult};
use crate::winws::WinwsManager;
use crate::{autostart, bcu, diag, discord, lists, quic, selfupdate, updater, util};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RunStatus {
    Idle,
    Starting,
    Testing,
    Active,
    Reconnecting,
    NoInternet,
    Error,
    Stopped,
}

impl RunStatus {
    pub fn label(self) -> &'static str {
        match self {
            RunStatus::Idle => "Готово к запуску",
            RunStatus::Starting => "Запуск…",
            RunStatus::Testing => "Проверка стратегий…",
            RunStatus::Active => "Обход активен",
            RunStatus::Reconnecting => "Переподключение…",
            RunStatus::NoInternet => "Нет интернета",
            RunStatus::Error => "Ошибка",
            RunStatus::Stopped => "Остановлено",
        }
    }
}

#[derive(Clone, Debug, Default)]
pub struct UpdateInfo {
    pub checked: bool,
    pub zapret_tag: String,
    pub zapret_newer: bool,
    pub zapret_error: String,
    pub manager_tag: String,
    pub manager_newer: bool,
    pub manager_error: String,
}

#[derive(Clone, Debug)]
pub struct DownloadState {
    pub label: String,
    pub received: u64,
    pub total: u64,
}

pub enum Cmd {
    Benchmark { quick: bool },
    Switch(String),
    Reconnect,
    Stop,
    Rescan,
    UpdateSettings(Settings),
    ClosePythonManager,
    CheckUpdates,
    InstallZapretUpdate,
    InstallManagerUpdate,
    RestoreBackup(String),
    ExportDiagnostics,
    InstallBcu,
    RemoveBcu,
    LaunchBcu,
    InstallDiscord,
    LaunchDiscord,
    Translate { url: String, options: TranslateOptions },
    Quit,
}

#[derive(Clone, Debug)]
pub struct LogEntry {
    pub time: String,
    pub level: String,
    pub message: String,
}

#[derive(Clone)]
pub struct UiState {
    pub status: RunStatus,
    pub detail: String,
    pub current: Option<String>,
    pub strategies: Vec<Strategy>,
    pub warnings: Vec<String>,
    pub ratings: BTreeMap<String, Rating>,
    pub logs: Vec<LogEntry>,
    pub progress: Option<(usize, usize, String)>,
    pub busy: bool,
    pub busy_label: String,
    pub cancel_requested: bool,
    pub root: Option<PathBuf>,
    pub settings: Settings,
    pub last_strategy: String,
    pub last_report: Option<String>,
    pub coverage: BTreeMap<String, bool>,
    pub last_benchmark_ok: Option<bool>,
    pub python_running: bool,
    pub download: Option<DownloadState>,
    pub notice: Option<(String, Instant)>,
    pub discord_exe: Option<String>,
    pub discord_version: String,
    pub bcu_exe: Option<String>,
    pub bcu_version: String,
    pub zapret_version: String,
    pub update_info: Option<UpdateInfo>,
    pub backups: Vec<String>,
    pub last_diagnostics: Option<String>,
    pub exit_requested: bool,
    pub translate_progress: Option<TranslateProgress>,
    pub translate_result: Option<TranslateResult>,
}

impl UiState {
    pub fn new(config: &Config) -> Self {
        let translate_result = if !config.last_translation.is_empty()
            && std::path::Path::new(&config.last_translation).is_file()
        {
            Some(TranslateResult::from_video(std::path::Path::new(
                &config.last_translation,
            )))
        } else {
            None
        };
        Self {
            status: RunStatus::Idle,
            detail: "Инициализация…".to_string(),
            current: None,
            strategies: Vec::new(),
            warnings: Vec::new(),
            ratings: config.ratings.clone(),
            logs: Vec::new(),
            progress: None,
            busy: true,
            busy_label: String::new(),
            cancel_requested: false,
            root: None,
            settings: config.settings.clone(),
            last_strategy: config.last_strategy.clone(),
            last_report: None,
            coverage: BTreeMap::new(),
            last_benchmark_ok: None,
            python_running: false,
            download: None,
            notice: None,
            discord_exe: None,
            discord_version: String::new(),
            bcu_exe: None,
            bcu_version: String::new(),
            zapret_version: config.zapret_version.clone(),
            update_info: None,
            backups: Vec::new(),
            last_diagnostics: None,
            exit_requested: false,
            translate_progress: None,
            translate_result,
        }
    }
}

pub fn spawn(
    state: Arc<Mutex<UiState>>,
    rx: Receiver<Cmd>,
    config_path: PathBuf,
    logs_dir: PathBuf,
    quit: Arc<AtomicBool>,
) -> std::thread::JoinHandle<()> {
    std::thread::Builder::new()
        .name("zm-controller".to_string())
        .spawn(move || {
            let mut controller = Controller::new(state, config_path, logs_dir, quit);
            controller.run(rx);
        })
        .expect("не удалось запустить поток контроллера")
}

/// Короткий список непройденных проб для журнала (чтобы и в INFO-логе было видно, что именно упало).
/// Критичные пробы идут первыми.
fn failure_brief(report: &Report) -> String {
    let mut failed: Vec<&crate::probes::ProbeResult> = report
        .results
        .iter()
        .filter(|r| !r.ok && r.critical)
        .collect();
    failed.extend(report.results.iter().filter(|r| !r.ok && !r.critical));
    let total = failed.len();
    let items: Vec<String> = failed
        .into_iter()
        .take(4)
        .map(|f| {
            let reason = if !f.error.is_empty() {
                let r: String = f.error.chars().take(44).collect();
                r
            } else if let Some(code) = f.status {
                format!("HTTP {}", code)
            } else {
                "fail".to_string()
            };
            format!("{} [{}]", f.name, reason)
        })
        .collect();
    if total == 0 {
        String::new()
    } else if total > items.len() {
        format!(" · не прошли ({}): {}; …", total, items.join("; "))
    } else {
        format!(" · не прошли: {}", items.join("; "))
    }
}

/// Честное описание результата проверки для статуса/лога активной стратегии.
fn report_detail(report: &Report) -> String {
    let mut detail = String::new();
    if report.critical_ok() {
        detail.push_str("Discord и YouTube доступны");
    } else {
        let failed: Vec<String> = report
            .results
            .iter()
            .filter(|r| r.critical && !r.ok)
            .map(|r| {
                if r.error.is_empty() {
                    r.name.clone()
                } else {
                    format!("{}: {}", r.name, r.error)
                }
            })
            .collect();
        detail.push_str(&format!(
            "не проходят критичные проверки: {}",
            failed.join("; ")
        ));
    }
    detail.push_str(&format!(" · {}", report.summary()));
    let missing = report.missing_services();
    if !missing.is_empty() {
        detail.push_str(&format!(" · нет: {}", missing.join(", ")));
    }
    detail
}

fn level_rank(level: &str) -> u8 {
    match level {
        "DEBUG" => 0,
        "INFO" => 1,
        "WARN" => 2,
        "ERROR" => 3,
        _ => 1,
    }
}

fn progress_closure(state: Arc<Mutex<UiState>>, label: String) -> impl FnMut(u64, u64) -> bool {
    move |received, total| {
        let Ok(mut st) = state.lock() else {
            return true;
        };
        if st.cancel_requested {
            return false;
        }
        st.download = Some(DownloadState {
            label: label.clone(),
            received,
            total,
        });
        true
    }
}

fn cancel_closure(state: &Arc<Mutex<UiState>>) -> impl Fn() -> bool + 'static {
    let state = state.clone();
    move || {
        state
            .lock()
            .map(|st| st.cancel_requested)
            .unwrap_or(false)
    }
}

struct Controller {
    state: Arc<Mutex<UiState>>,
    quit: Arc<AtomicBool>,
    config_path: PathBuf,
    logs_dir: PathBuf,
    config: Config,
    root: Option<PathBuf>,
    strategies: Vec<Strategy>,
    current: Option<Strategy>,
    winws: Option<WinwsManager>,
    status: RunStatus,
    log_file: Option<File>,
    log_date: String,
    fail_streak: u32,
    video_fail_streak: u32,
    last_switch_at: Instant,
    retry_at: Option<Instant>,
    last_watchdog_tick: Instant,
    watchdog_round: u32,
    started: bool,
    migrated: bool,
    zapret_version: String,
    latest_zapret: Option<updater::ReleaseInfo>,
    manager_release: Option<selfupdate::ManagerRelease>,
    python_running: bool,
    pending_python_resume: bool,
    last_python_check: Instant,
    last_log_prune: Instant,
}

impl Controller {
    fn new(
        state: Arc<Mutex<UiState>>,
        config_path: PathBuf,
        logs_dir: PathBuf,
        quit: Arc<AtomicBool>,
    ) -> Self {
        let legacy_config = std::env::var("LOCALAPPDATA")
            .ok()
            .filter(|s| !s.is_empty())
            .map(|base| PathBuf::from(base).join("ZapretManager").join("config.json"))
            .unwrap_or_default();
        let (config, migrated) = Config::load_or_migrate(&config_path, &legacy_config);
        {
            if let Ok(mut st) = state.lock() {
                st.settings = config.settings.clone();
                st.ratings = config.ratings.clone();
                st.last_strategy = config.last_strategy.clone();
                st.zapret_version = config.zapret_version.clone();
            }
        }
        let now = Instant::now();
        let zapret_version = config.zapret_version.clone();
        Self {
            state,
            quit,
            config_path,
            logs_dir,
            config,
            root: None,
            strategies: Vec::new(),
            current: None,
            winws: None,
            status: RunStatus::Idle,
            log_file: None,
            log_date: String::new(),
            fail_streak: 0,
            video_fail_streak: 0,
            last_switch_at: now.checked_sub(Duration::from_secs(120)).unwrap_or(now),
            retry_at: None,
            last_watchdog_tick: now,
            watchdog_round: 0,
            started: false,
            migrated,
            zapret_version,
            latest_zapret: None,
            manager_release: None,
            python_running: false,
            pending_python_resume: false,
            last_python_check: now.checked_sub(Duration::from_secs(10)).unwrap_or(now),
            last_log_prune: now.checked_sub(Duration::from_secs(7 * 3600)).unwrap_or(now),
        }
    }

    // ------------------------------------------------------------- primitives

    fn log(&mut self, level: &str, message: &str) {
        let now = Local::now();
        let entry = LogEntry {
            time: now.format("%H:%M:%S").to_string(),
            level: level.to_string(),
            message: message.to_string(),
        };
        if let Ok(mut st) = self.state.lock() {
            st.logs.push(entry);
            if st.logs.len() > 3000 {
                let excess = st.logs.len() - 2400;
                st.logs.drain(0..excess);
            }
        }
        self.write_log_file(level, message);
    }

    fn write_log_file(&mut self, level: &str, message: &str) {
        let threshold = level_rank(&self.config.settings.log_level);
        if level_rank(level) < threshold {
            return;
        }
        let now = Local::now();
        let date = now.format("%Y%m%d").to_string();
        if self.log_date != date || self.log_file.is_none() {
            let _ = std::fs::create_dir_all(&self.logs_dir);
            self.log_file = OpenOptions::new()
                .create(true)
                .append(true)
                .open(self.logs_dir.join(format!("manager-{}.log", date)))
                .ok();
            self.log_date = date;
        }
        if let Some(file) = self.log_file.as_mut() {
            let _ = writeln!(
                file,
                "{} [{}] {}",
                now.format("%Y-%m-%d %H:%M:%S"),
                level,
                message
            );
        }
    }

    fn run_translate(&mut self, url: &str, options: &TranslateOptions) {
        if self.config.settings.tr_engine != options.engine
            || self.config.settings.tr_model != options.model
            || self.config.settings.tr_voice != options.voice
            || self.config.settings.tr_dub_file != options.dub_file
        {
            self.config.settings.tr_engine = options.engine.clone();
            self.config.settings.tr_model = options.model.clone();
            self.config.settings.tr_voice = options.voice.clone();
            self.config.settings.tr_dub_file = options.dub_file;
            let _ = self.config.save(&self.config_path);
            if let Ok(mut st) = self.state.lock() {
                st.settings = self.config.settings.clone();
            }
        }
        self.log(
            "INFO",
            &format!(
                "Переводчик: запрос «{}» (движок {}, модель {}, голос {}, дубляж: {})",
                url,
                if options.engine == "whisper" { "whisper" } else { "yandex" },
                options.model,
                options.voice,
                if options.dub_file { "да" } else { "нет" }
            ),
        );
        let state = self.state.clone();
        let mut collected: Vec<(String, String)> = Vec::new();
        let cancel_state = self.state.clone();
        let cancel = move || {
            cancel_state
                .lock()
                .map(|st| st.cancel_requested)
                .unwrap_or(false)
        };
        let result = {
            let mut emit = |ev: TransEvent| match ev {
                TransEvent::Log(level, msg) => {
                    collected.push((level.to_string(), msg.clone()));
                    if let Ok(mut st) = state.lock() {
                        st.logs.push(LogEntry {
                            time: Local::now().format("%H:%M:%S").to_string(),
                            level: level.to_string(),
                            message: msg,
                        });
                        if st.logs.len() > 3000 {
                            let excess = st.logs.len() - 2400;
                            st.logs.drain(0..excess);
                        }
                    }
                }
                TransEvent::Stage {
                    name,
                    frac,
                    detail,
                } => {
                    if let Ok(mut st) = state.lock() {
                        st.translate_progress = Some(TranslateProgress {
                            stage: name.to_string(),
                            fraction: frac,
                            detail,
                        });
                    }
                }
            };
            translator::translate_url(url, options, &mut emit, &cancel)
        };
        if let Ok(mut st) = self.state.lock() {
            st.translate_progress = None;
        }
        for (level, msg) in &collected {
            self.write_log_file(level, msg);
        }
        match result {
            Ok(res) => {
                self.config.last_translation = res.video.clone();
                let _ = self.config.save(&self.config_path);
                if let Ok(mut st) = self.state.lock() {
                    st.translate_result = Some(res.clone());
                }
                self.log("INFO", &format!("Перевод готов: {}", res.video));
                self.notify("Видео переведено — можно смотреть здесь же");
            }
            Err(e) => {
                let cancelled = e == translator::CANCELLED || e.contains("тменено");
                if cancelled {
                    self.log("WARN", "Перевод отменён пользователем");
                    self.notify("Перевод отменён");
                } else {
                    self.log("ERROR", &format!("Перевод не удался: {}", e));
                    self.notify("Перевод не удался — подробности в журнале");
                }
            }
        }
        self.reset_cancel();
    }

    fn notify(&mut self, text: &str) {
        if let Ok(mut st) = self.state.lock() {
            st.notice = Some((text.to_string(), Instant::now()));
        }
    }

    fn set_status(&mut self, status: RunStatus, detail: &str) {
        self.status = status;
        if let Ok(mut st) = self.state.lock() {
            st.status = status;
            st.detail = detail.to_string();
        }
    }

    fn set_busy(&mut self, busy: bool) {
        if let Ok(mut st) = self.state.lock() {
            st.busy = busy;
            if !busy {
                st.progress = None;
                st.download = None;
                st.busy_label.clear();
            }
        }
    }

    fn set_busy_label(&mut self, label: &str) {
        if let Ok(mut st) = self.state.lock() {
            st.busy_label = label.to_string();
        }
    }

    fn clear_download(&mut self) {
        if let Ok(mut st) = self.state.lock() {
            st.download = None;
        }
    }

    fn set_progress(&mut self, progress: Option<(usize, usize, String)>) {
        if let Ok(mut st) = self.state.lock() {
            st.progress = progress;
        }
    }

    fn reset_cancel(&mut self) {
        if let Ok(mut st) = self.state.lock() {
            st.cancel_requested = false;
        }
    }

    fn cancel(&self) -> bool {
        self.state
            .lock()
            .map(|st| st.cancel_requested)
            .unwrap_or(false)
    }

    fn save_config(&mut self) {
        self.config.save(&self.config_path);
        if let Ok(mut st) = self.state.lock() {
            st.ratings = self.config.ratings.clone();
            st.last_strategy = self.config.last_strategy.clone();
            st.settings = self.config.settings.clone();
            st.zapret_version = self.zapret_version.clone();
        }
    }

    fn sleep_interruptible(&self, seconds: f32) -> bool {
        let deadline = Instant::now() + Duration::from_secs_f32(seconds.max(0.0));
        loop {
            if self.quit.load(Ordering::SeqCst) || self.cancel() {
                return false;
            }
            let now = Instant::now();
            if now >= deadline {
                return true;
            }
            sleep((deadline - now).min(Duration::from_millis(100)));
        }
    }

    fn refresh_derived_state(&mut self) {
        let dex = discord::find_executable();
        let dver = if dex.is_some() {
            discord::installed_version()
        } else {
            String::new()
        };
        let bex = bcu::find_executable();
        let bver = if bex.is_some() {
            bcu::installed_version()
        } else {
            String::new()
        };
        let backups: Vec<String> = updater::list_backups(&paths::backups_dir())
            .iter()
            .map(|p| p.display().to_string())
            .collect();
        if let Ok(mut st) = self.state.lock() {
            st.discord_exe = dex.map(|p| p.display().to_string());
            st.discord_version = dver;
            st.bcu_exe = bex.map(|p| p.display().to_string());
            st.bcu_version = bver;
            st.zapret_version = self.zapret_version.clone();
            st.backups = backups;
            st.python_running = self.python_running;
        }
    }

    fn ensure_zapret_version(&mut self) {
        if self.zapret_version.is_empty() {
            if let Some(root) = &self.root {
                let detected = updater::detect_local_version(root);
                if !detected.is_empty() {
                    self.zapret_version = detected.clone();
                    self.config.zapret_version = detected;
                    let _ = self.config.save(&self.config_path);
                }
            }
        }
        if let Ok(mut st) = self.state.lock() {
            st.zapret_version = self.zapret_version.clone();
        }
    }

    fn prune_logs(&mut self) {
        let keep_days = self.config.settings.log_keep_days.max(1);
        let cutoff = SystemTime::now()
            .checked_sub(Duration::from_secs(keep_days * 86400))
            .unwrap_or(SystemTime::UNIX_EPOCH);
        let today = Local::now().format("%Y%m%d").to_string();
        let mut removed = 0usize;
        let mut winws_logs: Vec<(SystemTime, PathBuf)> = Vec::new();
        if let Ok(rd) = std::fs::read_dir(&self.logs_dir) {
            for entry in rd.flatten() {
                let name = entry.file_name().to_string_lossy().to_string();
                let path = entry.path();
                let Ok(meta) = entry.metadata() else {
                    continue;
                };
                if !meta.is_file() {
                    continue;
                }
                let modified = meta.modified().unwrap_or(SystemTime::UNIX_EPOCH);
                if name.starts_with("winws-") && name.ends_with(".log") {
                    if modified < cutoff {
                        if std::fs::remove_file(&path).is_ok() {
                            removed += 1;
                        }
                    } else {
                        winws_logs.push((modified, path));
                    }
                } else if name.starts_with("manager-")
                    && name.ends_with(".log")
                    && !name.contains(&today)
                    && modified < cutoff
                {
                    if std::fs::remove_file(&path).is_ok() {
                        removed += 1;
                    }
                }
            }
        }
        winws_logs.sort_by(|a, b| b.0.cmp(&a.0));
        for (_, path) in winws_logs.into_iter().skip(100) {
            if std::fs::remove_file(&path).is_ok() {
                removed += 1;
            }
        }
        if removed > 0 {
            self.log("DEBUG", &format!("Журнал: удалено файлов - {}", removed));
        }
        self.last_log_prune = Instant::now();
    }

    // ------------------------------------------------------------ winws helpers

    fn is_running(&mut self) -> bool {
        self.winws
            .as_mut()
            .map(|w| w.is_running())
            .unwrap_or(false)
    }

    fn poll_code(&mut self) -> Option<i32> {
        self.winws.as_mut().and_then(|w| w.poll())
    }

    fn winws_tail(&self) -> String {
        self.winws
            .as_ref()
            .map(|w| w.tail(14))
            .unwrap_or_default()
    }

    fn any_running(&self) -> bool {
        self.winws.as_ref().map(|w| w.any_running()).unwrap_or(false)
    }

    fn stop_winws(&mut self) {
        if let Some(w) = self.winws.as_mut() {
            w.stop();
        }
    }

    fn kill_all_now(&mut self, reason: &str) {
        if self.any_running() {
            self.log("INFO", &format!("Завершаю winws/winws2 ({})", reason));
        }
        if let Some(w) = self.winws.as_mut() {
            w.kill_all(reason);
        }
    }

    fn start_winws(&mut self, strategy: &Strategy) -> bool {
        let outcome: Result<(String, Option<String>), String> = match self.winws.as_mut() {
            Some(w) => match w.start(strategy) {
                Ok(()) => Ok((
                    w.last_exe()
                        .map(|p| p.display().to_string())
                        .unwrap_or_default(),
                    w.last_log_path().map(|p| p.display().to_string()),
                )),
                Err(e) => Err(e.0),
            },
            None => Err("Менеджер winws не инициализирован (не найдена папка zapret)".to_string()),
        };
        match outcome {
            Ok((exe, log_path)) => {
                self.log(
                    "INFO",
                    &format!("Запуск стратегии «{}»: {}", strategy.name, exe),
                );
                self.log(
                    "DEBUG",
                    &format!("Команда: {} {}", exe, strategy.preview()),
                );
                if let Some(path) = log_path {
                    self.log("DEBUG", &format!("Лог winws: {}", path));
                }
                true
            }
            Err(err) => {
                self.log("ERROR", &format!("{}: {}", strategy.name, err));
                self.record_start_failure(strategy, &err);
                false
            }
        }
    }

    // ---------------------------------------------------------------- records

    fn record(&mut self, strategy: &Strategy, report: &Report, ok: bool) {
        let errors = report
            .failures()
            .iter()
            .map(|item| {
                let reason = if !item.error.is_empty() {
                    item.error.clone()
                } else if let Some(code) = item.status {
                    format!("HTTP {}", code)
                } else {
                    "fail".to_string()
                };
                format!("{}: {}", item.name, reason)
            })
            .collect::<Vec<_>>()
            .join("; ");
        let entry = Rating {
            ok,
            success_rate: Some((report.success_rate() * 1000.0).round() / 1000.0),
            avg_ms: report.avg_ms(),
            score: Some(report.score()),
            error: errors.chars().take(400).collect(),
            tested_at: Local::now().format("%Y-%m-%dT%H:%M:%S").to_string(),
        };
        self.config.ratings.insert(strategy.key.clone(), entry);
        self.publish_coverage(report, false);
        self.save_config();
    }

    fn record_start_failure(&mut self, strategy: &Strategy, error: &str) {
        let entry = self
            .config
            .ratings
            .entry(strategy.key.clone())
            .or_default();
        entry.ok = false;
        entry.error = error.chars().take(400).collect();
        entry.tested_at = Local::now().format("%Y-%m-%dT%H:%M:%S").to_string();
        self.save_config();
    }

    fn publish_coverage(&mut self, report: &Report, update_report: bool) {
        let mut groups: Vec<(String, bool)> = Vec::new();
        for group in ["discord", "youtube", "telegram", "whatsapp", "instagram"] {
            let items: Vec<&probes::ProbeResult> =
                report.results.iter().filter(|r| r.group == group).collect();
            if !items.is_empty() {
                groups.push((group.to_string(), items.iter().any(|r| r.ok)));
            }
        }
        if let Ok(mut st) = self.state.lock() {
            for (group, ok) in groups {
                st.coverage.insert(group, ok);
            }
            if update_report {
                st.last_report = Some(report.summary());
            }
        }
    }

    // --------------------------------------------------------------- candidates

    fn ordered_candidates(&self, skip: Option<&str>) -> Vec<Strategy> {
        let mut out: Vec<Strategy> = Vec::new();
        let mut seen: Vec<String> = Vec::new();
        let add = |candidate: Option<&Strategy>,
                   out: &mut Vec<Strategy>,
                   seen: &mut Vec<String>| {
            let Some(s) = candidate else {
                return;
            };
            if seen.iter().any(|k| k == &s.key) {
                return;
            }
            if let Some(skip) = skip {
                if s.key == skip {
                    return;
                }
            }
            seen.push(s.key.clone());
            out.push(s.clone());
        };

        add(
            self.strategies
                .iter()
                .find(|s| s.key == self.config.last_strategy),
            &mut out,
            &mut seen,
        );
        let mut ranked: Vec<(&String, &Rating)> = self
            .config
            .ratings
            .iter()
            .filter(|(_, r)| r.ok)
            .collect();
        ranked.sort_by(|a, b| b.1.score.unwrap_or(0).cmp(&a.1.score.unwrap_or(0)));
        for (key, _) in ranked {
            add(
                self.strategies.iter().find(|s| &s.key == key),
                &mut out,
                &mut seen,
            );
        }
        for s in &self.strategies {
            add(Some(s), &mut out, &mut seen);
        }
        out
    }

    // ------------------------------------------------------------------ rescan

    fn rescan(&mut self, announce: bool) {
        if self.root.is_none() {
            let configured = if self.config.zapret_root.is_empty() {
                None
            } else {
                Some(self.config.zapret_root.as_str())
            };
            self.root = paths::find_zapret_root(configured);
            if let Some(root) = &self.root {
                let root_text = root.display().to_string();
                if self.config.zapret_root != root_text {
                    self.config.zapret_root = root_text;
                    let _ = self.config.save(&self.config_path);
                }
                if self.winws.is_none() {
                    self.winws = Some(WinwsManager::new(root.clone(), self.logs_dir.clone()));
                }
            }
        }
        let Some(root) = self.root.clone() else {
            if let Ok(mut st) = self.state.lock() {
                st.root = None;
                st.strategies = Vec::new();
            }
            return;
        };
        let (strategies, warnings) = strategies::scan_strategies(&root);
        self.strategies = strategies;
        if let Ok(mut st) = self.state.lock() {
            st.root = Some(root.clone());
            st.strategies = self.strategies.clone();
            st.warnings = warnings.clone();
        }
        if announce {
            self.log(
                "INFO",
                &format!(
                    "Найдено стратегий: {} ({})",
                    self.strategies.len(),
                    root.display()
                ),
            );
            for w in &warnings {
                self.log("WARN", w);
            }
        }
    }

    /// Применяет настройки к папке zapret: YouTube WS + списки + предупреждения.
    fn apply_lists_to_root(&mut self, log_messages: bool) {
        let Some(root) = self.root.clone() else {
            return;
        };
        let s = self.config.settings.clone();
        let changed =
            match strategies::set_youtube_ws(&root, &s.youtube_ws) {
                Some(msg) => {
                    if log_messages {
                        self.log("INFO", &msg);
                    }
                    true
                }
                None => false,
            };
        if changed {
            self.rescan(false);
        }
        let mut messages: Vec<(String, String)> = Vec::new();
        if s.extra_services {
            if let Some(m) = lists::ensure_service_domains(&root) {
                messages.push(("INFO".into(), m));
            }
        }
        if let Some(m) = lists::ensure_exclude_domains(&root) {
            messages.push(("INFO".into(), m));
        }
        if let Some(m) = lists::set_rutracker(&root, s.rutracker) {
            messages.push(("INFO".into(), m));
        }
        if let Some(m) = lists::set_custom_sites(&root, &s.custom_sites) {
            messages.push(("INFO".into(), m));
        }
        if let Some(m) = lists::set_excluded_sites(&root, &s.excluded_sites) {
            messages.push(("INFO".into(), m));
        }
        if let Some(m) = lists::strip_core_exclusions(&root) {
            messages.push(("WARN".into(), m));
        }
        for w in lists::build_warnings(&root) {
            messages.push(("WARN".into(), w));
        }
        if log_messages {
            for (level, m) in messages {
                self.log(&level, &m);
            }
        }
    }

    fn apply_settings_soft(&mut self) {
        if self.root.is_some() {
            self.apply_lists_to_root(true);
        }
    }

    fn update_settings(&mut self, mut settings: Settings) {
        let old = self.config.settings.clone();
        settings.clamp();
        self.config.settings = settings;
        let _ = self.config.save(&self.config_path);

        if self.config.settings.autostart != old.autostart {
            let (ok, msg) = if self.config.settings.autostart {
                autostart::enable()
            } else {
                autostart::disable()
            };
            if ok {
                self.log("INFO", &msg);
            } else {
                self.log("ERROR", &format!("Автозапуск: {}", msg));
                self.config.settings.autostart = autostart::is_enabled();
                let _ = self.config.save(&self.config_path);
            }
        }
        if self.config.settings.force_tcp != old.force_tcp {
            for (level, msg) in quic::apply(self.config.settings.force_tcp) {
                self.log(level, &msg);
            }
        }
        self.apply_settings_soft();
        self.save_config();
        self.log("INFO", "Настройки сохранены");
    }

    // ------------------------------------------------------------ environment

    fn prepare_environment(&mut self) {
        let Some(root) = self.root.clone() else {
            return;
        };
        if self.winws.is_none() {
            self.winws = Some(WinwsManager::new(root.clone(), self.logs_dir.clone()));
        }
        let mut messages: Vec<(String, String)> = Vec::new();
        if let Some(w) = self.winws.as_mut() {
            if let Some(msg) = w.stop_conflicting_service() {
                messages.push(("WARN".into(), msg));
            }
            if w.any_running() {
                messages.push((
                    "INFO".into(),
                    "Завершаю работающий winws/winws2 перед запуском".into(),
                ));
                w.kill_all("запуск");
            }
            for msg in w.ensure_user_lists() {
                messages.push(("INFO".into(), msg));
            }
        }
        for (level, msg) in messages {
            self.log(&level, &msg);
        }

        let browsers = quic::detect_browsers();
        if !browsers.is_empty() {
            self.log(
                "DEBUG",
                &format!(
                    "Force TCP: браузеры - {}",
                    browsers
                        .iter()
                        .map(|(n, _)| n.clone())
                        .collect::<Vec<_>>()
                        .join(", ")
                ),
            );
        }
        for (level, msg) in quic::apply(self.config.settings.force_tcp) {
            self.log(level, &msg);
        }
        self.apply_lists_to_root(true);
    }

    // ---------------------------------------------------------------- startup

    fn do_startup(&mut self) {
        self.set_busy(true);
        self.set_busy_label("");
        self.started = false;
        self.pending_python_resume = false;
        self.prune_logs();
        self.refresh_derived_state();
        self.rescan(false);
        if self.root.is_none() || self.strategies.is_empty() {
            self.set_status(
                RunStatus::Error,
                "Не найдена папка zapret со стратегиями general*.bat",
            );
            self.log(
                "ERROR",
                "Не найдена папка zapret со стратегиями general*.bat. Укажите ZAPRET_ROOT или положите программу рядом с папкой zapret.",
            );
            self.set_busy(false);
            self.started = true;
            return;
        }
        self.ensure_zapret_version();
        let root_text = self
            .root
            .as_ref()
            .map(|p| p.display().to_string())
            .unwrap_or_default();
        self.log("INFO", &format!("Папка zapret: {}", root_text));
        self.log(
            "INFO",
            &format!("Найдено стратегий: {}", self.strategies.len()),
        );

        // Python-менеджер конфликтует за winws2 — не начинаем, пока он запущен.
        let py = !crate::winws::python_manager_pids().is_empty();
        self.python_running = py;
        if let Ok(mut st) = self.state.lock() {
            st.python_running = py;
        }
        if py {
            self.pending_python_resume = true;
            self.log(
                "WARN",
                "Обнаружен запущенный Python-менеджер Zapret Manager — он конфликтует за winws2. Закройте его (кнопка «Закрыть Python-менеджер» или трей → Выход).",
            );
            self.set_status(
                RunStatus::Error,
                "Python-менеджер Zapret Manager ещё запущен — закройте его",
            );
            self.notify("Python-менеджер Zapret Manager ещё запущен — закройте его");
            self.set_busy(false);
            self.started = true;
            return;
        }

        self.set_status(RunStatus::Starting, "Подготовка окружения…");
        self.prepare_environment();
        if self.config.settings.autostart {
            let (ok, msg) = autostart::repair_if_needed();
            self.log(if ok { "INFO" } else { "WARN" }, &format!("Автозапуск: {}", msg));
        }

        let last = self
            .strategies
            .iter()
            .find(|s| s.key == self.config.last_strategy)
            .cloned();
        if let Some(last) = last {
            if last.valid() {
                self.log(
                    "INFO",
                    &format!("Пробую последнюю успешную стратегию: {}", last.name),
                );
                if self.try_strategy(&last, true, false) {
                    self.finish_startup();
                    return;
                }
                self.log(
                    "WARN",
                    "Последняя стратегия не работает — запускаю перебор",
                );
            } else {
                self.log(
                    "WARN",
                    &format!(
                        "Последняя стратегия «{}» невалидна: {}",
                        last.name,
                        last.validation_errors.join("; ")
                    ),
                );
            }
        }
        let quick = self.config.settings.quick_search;
        self.benchmark(quick, "старт");
        self.finish_startup();
    }

    fn finish_startup(&mut self) {
        self.started = true;
        self.set_busy(false);
        self.refresh_derived_state();
        if self.config.settings.auto_update
            && self.zapret_update_due()
            && !self.cancel()
            && !self.quit.load(Ordering::SeqCst)
        {
            self.log(
                "INFO",
                "Автопроверка обновлений zapret (включено автообновление)…",
            );
            self.set_busy(true);
            self.set_busy_label("Проверка обновлений…");
            self.check_updates(false);
            self.set_busy(false);
        }
    }

    fn zapret_update_due(&self) -> bool {
        let today = Local::now().format("%Y-%m-%d").to_string();
        let last = self.config.last_update_check.trim();
        if last.is_empty() {
            return true;
        }
        !last.starts_with(&today)
    }

    // ------------------------------------------------------ python conflict

    fn check_python_manager(&mut self) {
        if self.last_python_check.elapsed() < Duration::from_millis(1500) {
            return;
        }
        self.last_python_check = Instant::now();
        let running = !crate::winws::python_manager_pids().is_empty();
        if running == self.python_running {
            return;
        }
        self.python_running = running;
        if let Ok(mut st) = self.state.lock() {
            st.python_running = running;
        }
        if running {
            self.log(
                "WARN",
                "Обнаружен запущенный Python-менеджер Zapret Manager — он конфликтует с winws2. Нажмите «Закрыть Python-менеджер».",
            );
        } else {
            self.log("INFO", "Python-менеджер Zapret Manager закрыт");
            if self.started && self.pending_python_resume && !self.quit.load(Ordering::SeqCst) {
                self.pending_python_resume = false;
                self.set_busy(true);
                self.set_busy_label("Запуск после закрытия Python-менеджера…");
                self.after_python_closed();
                self.set_busy(false);
            }
        }
    }

    fn close_python_manager(&mut self) {
        if !crate::winws::python_manager_pids().is_empty() {
            self.log("INFO", "Закрываю Python-менеджер Zapret Manager…");
            crate::winws::run_hidden_status(
                "taskkill",
                &["/F", "/T", "/IM", "ZapretManager.exe"],
                Duration::from_secs(15),
            );
            for _ in 0..20 {
                if crate::winws::python_manager_pids().is_empty() {
                    break;
                }
                sleep(Duration::from_millis(250));
            }
            sleep(Duration::from_millis(500));
        }
        let still = !crate::winws::python_manager_pids().is_empty();
        self.python_running = still;
        if let Ok(mut st) = self.state.lock() {
            st.python_running = still;
        }
        if still {
            self.log("WARN", "Не удалось закрыть Python-менеджер (нужны права администратора?)");
            self.set_status(RunStatus::Error, "Python-менеджер всё ещё запущен");
            return;
        }
        self.log("INFO", "Python-менеджер закрыт — запускаю обход");
        self.kill_all_now("закрытие Python-менеджера");
        self.pending_python_resume = false;
        self.after_python_closed();
    }

    fn after_python_closed(&mut self) {
        self.rescan(false);
        if self.root.is_none() || self.strategies.is_empty() {
            self.set_status(RunStatus::Error, "Нет доступных стратегий general*.bat");
            return;
        }
        self.prepare_environment();
        let last = self
            .strategies
            .iter()
            .find(|s| s.key == self.config.last_strategy && s.valid())
            .cloned();
        if let Some(last) = last {
            self.log(
                "INFO",
                &format!("Пробую последнюю успешную стратегию: {}", last.name),
            );
            if self.try_strategy(&last, true, false) {
                return;
            }
            self.log(
                "WARN",
                "Последняя стратегия не работает — запускаю перебор",
            );
        }
        let quick = self.config.settings.quick_search;
        self.benchmark(quick, "после закрытия Python-менеджера");
    }

    // -------------------------------------------------------------- try/activate

    fn try_strategy(&mut self, strategy: &Strategy, full: bool, accept_partial: bool) -> bool {
        if self.quit.load(Ordering::SeqCst) || self.cancel() {
            return false;
        }
        let bench_wait = self.config.settings.bench_wait;
        self.set_status(RunStatus::Testing, &format!("Проверка «{}»", strategy.name));
        if !self.start_winws(strategy) {
            return false;
        }
        if !self.sleep_interruptible(bench_wait) {
            self.stop_winws();
            return false;
        }
        if !self.is_running() {
            let code = self.poll_code();
            let tail = self.winws_tail();
            let error = format!(
                "winws завершился (код {})",
                code.map(|c| c.to_string())
                    .unwrap_or_else(|| "?".to_string())
            );
            self.log("WARN", &format!("{}: {}", strategy.name, error));
            if !tail.is_empty() {
                self.log("DEBUG", &tail);
            }
            self.record_start_failure(strategy, &format!("{}. {}", error, tail));
            self.stop_winws();
            return false;
        }
        if !probes::base_internet_ok(2.0, 4.0) {
            self.log("WARN", "Нет базового интернета — проверка целей пропущена");
            self.current = Some(strategy.clone());
            if let Ok(mut st) = self.state.lock() {
                st.current = Some(strategy.key.clone());
            }
            self.set_status(
                RunStatus::NoInternet,
                "Нет доступа к интернету — обход ожидает сеть",
            );
            return true;
        }
        let settings = self.config.settings.clone();
        let report = probes::check_targets(
            self.root.as_deref(),
            settings.request_timeout,
            full,
            settings.extra_services,
        );
        let ok = report.ok(settings.min_success_rate);
        self.record(strategy, &report, ok);
        let brief = if ok {
            String::new()
        } else {
            failure_brief(&report)
        };
        self.log(
            if ok { "INFO" } else { "WARN" },
            &format!(
                "{}: {} — {}{}",
                strategy.name,
                report.summary(),
                if ok { "рабочая" } else { "не прошла" },
                brief
            ),
        );
        for f in report.failures().iter().take(4) {
            let reason = if !f.error.is_empty() {
                f.error.clone()
            } else if let Some(code) = f.status {
                format!("HTTP {}", code)
            } else {
                "fail".to_string()
            };
            self.log("DEBUG", &format!("  {}: {}", f.name, reason));
        }
        if !ok && !accept_partial {
            let tail = self.winws_tail();
            if !tail.is_empty() {
                self.log("DEBUG", &tail);
            }
            self.stop_winws();
            return false;
        }
        if !ok {
            self.log(
                "WARN",
                &format!(
                    "{}: запущена как лучшая частичная — {}",
                    strategy.name,
                    report.summary()
                ),
            );
        }
        self.activate(strategy, Some(&report));
        true
    }

    fn activate(&mut self, strategy: &Strategy, report: Option<&Report>) {
        self.current = Some(strategy.clone());
        self.config.last_strategy = strategy.key.clone();
        self.fail_streak = 0;
        self.video_fail_streak = 0;
        self.retry_at = None;
        self.last_switch_at = Instant::now();

        let mut detail = RunStatus::Active.label().to_string();
        if let Some(report) = report {
            detail = report_detail(report);
            let missing = report.missing_services();
            if !missing.is_empty() {
                let tail = if report.critical_ok() {
                    "это не мешает обходу YouTube/Discord (для них нужен VPN/прокси)"
                } else {
                    "и есть проблемы с основными проверками — см. статус"
                };
                self.log(
                    "WARN",
                    &format!("Недоступны: {} — {}", missing.join(", "), tail),
                );
            }
        }
        if let Ok(mut st) = self.state.lock() {
            st.current = Some(strategy.key.clone());
        }
        self.save_config();
        if let Some(r) = report {
            self.publish_coverage(r, true);
        }
        self.set_status(RunStatus::Active, &detail);
        self.log(
            "INFO",
            &format!("Активная стратегия: {} ({})", strategy.name, detail),
        );
    }

    // ---------------------------------------------------------------- benchmark

    fn benchmark(&mut self, quick: bool, reason: &str) {
        if self.root.is_none() || self.strategies.is_empty() {
            self.set_status(RunStatus::Error, "Нет доступных стратегий general*.bat");
            return;
        }
        self.set_progress(None);
        self.set_status(
            RunStatus::Testing,
            &format!("Перебор стратегий ({})…", reason),
        );
        self.log(
            "INFO",
            &format!(
                "Бенчмарк: режим {}, причина: {}",
                if quick { "быстрый" } else { "полный" },
                reason
            ),
        );
        self.benchmark_inner(quick, reason);
        self.set_progress(None);
        self.reset_cancel();
    }

    fn benchmark_inner(&mut self, quick: bool, reason: &str) {
        let Some(root) = self.root.clone() else {
            return;
        };
        if !probes::base_internet_ok(2.0, 4.0) {
            self.log("WARN", "Бенчмарк отложен: нет базового интернета");
            self.set_status(
                RunStatus::NoInternet,
                "Нет доступа к интернету — проверка отложена",
            );
            self.retry_at = Some(Instant::now() + Duration::from_secs(60));
            return;
        }
        if self.any_running() {
            self.log("INFO", "Завершаю работающий winws/winws2 перед перебором");
        }
        let mut created: Vec<String> = Vec::new();
        if let Some(w) = self.winws.as_mut() {
            w.kill_all("бенчмарк");
            created = w.ensure_user_lists();
        }
        for msg in created {
            self.log("INFO", &msg);
        }
        self.apply_lists_to_root(true);
        self.current = None;
        if let Ok(mut st) = self.state.lock() {
            st.current = None;
        }

        let ordered = self.ordered_candidates(None);
        let candidates: Vec<Strategy> = ordered.iter().filter(|s| s.valid()).cloned().collect();
        for strategy in ordered.iter().filter(|s| !s.valid()) {
            self.log(
                "WARN",
                &format!(
                    "Стратегия «{}» пропущена: {}",
                    strategy.name,
                    strategy.validation_errors.join("; ")
                ),
            );
        }
        if candidates.is_empty() {
            self.set_status(
                RunStatus::Error,
                "Все стратегии невалидны — проверьте файлы zapret",
            );
            self.log("ERROR", "Все стратегии невалидны, запускать нечего");
            return;
        }
        let total = candidates.len();
        let mut working: Vec<(Strategy, Report)> = Vec::new();
        // (стратегия, отчёт, полная ли проверка была): быстрая проверка — всего 3 пробы,
        // её нельзя ставить в один ряд с полным отчётом на 26 целей.
        let mut partial: Vec<(Strategy, Report, bool)> = Vec::new();

        for (index, strategy) in candidates.iter().enumerate() {
            if self.cancel() || self.quit.load(Ordering::SeqCst) {
                break;
            }
            self.set_progress(Some((index + 1, total, strategy.name.clone())));
            self.log("INFO", &format!("[{}/{}] {}", index + 1, total, strategy.name));

            if !self.start_winws(strategy) {
                continue;
            }
            let bench_wait = self.config.settings.bench_wait;
            if !self.sleep_interruptible(bench_wait) {
                self.stop_winws();
                break;
            }
            if !self.is_running() {
                let code = self.poll_code();
                let tail = self.winws_tail();
                let error = format!(
                    "winws завершился (код {})",
                    code.map(|c| c.to_string())
                        .unwrap_or_else(|| "?".to_string())
                );
                self.log("WARN", &format!("  {}", error));
                if !tail.is_empty() {
                    self.log("DEBUG", &tail);
                }
                self.record_start_failure(strategy, &format!("{}. {}", error, tail));
                self.stop_winws();
                continue;
            }

            let settings = self.config.settings.clone();
            let fast = probes::check_targets(
                Some(&root),
                settings.request_timeout,
                false,
                settings.extra_services,
            );
            if !fast.critical_ok() {
                self.record(strategy, &fast, false);
                self.log(
                    "WARN",
                    &format!(
                        "  быстрая проверка не пройдена: {}{}",
                        fast.summary(),
                        failure_brief(&fast)
                    ),
                );
                for f in fast.failures().iter().take(3) {
                    let reason = if !f.error.is_empty() {
                        f.error.clone()
                    } else if let Some(code) = f.status {
                        format!("HTTP {}", code)
                    } else {
                        "fail".to_string()
                    };
                    self.log("DEBUG", &format!("    {}: {}", f.name, reason));
                }
                partial.push((strategy.clone(), fast, false));
                self.stop_winws();
                continue;
            }

            let report = probes::check_targets(
                Some(&root),
                settings.request_timeout,
                true,
                settings.extra_services,
            );
            let ok = report.ok(settings.min_success_rate);
            self.record(strategy, &report, ok);
            let brief = if ok {
                String::new()
            } else {
                failure_brief(&report)
            };
            self.log(
                if ok { "INFO" } else { "WARN" },
                &format!(
                    "  {} — {}{}",
                    report.summary(),
                    if ok { "OK" } else { "частично" },
                    brief
                ),
            );
            if ok {
                working.push((strategy.clone(), report.clone()));
                if quick {
                    self.log("INFO", "Быстрый поиск: найдена рабочая стратегия");
                    self.activate(strategy, Some(&report));
                    self.notify(&format!("Выбрана стратегия: {}", strategy.name));
                    if let Ok(mut st) = self.state.lock() {
                        st.last_benchmark_ok = Some(true);
                    }
                    return;
                }
            } else {
                partial.push((strategy.clone(), report.clone(), true));
            }
            self.stop_winws();
        }

        if self.cancel() || self.quit.load(Ordering::SeqCst) {
            self.stop_winws();
            if self.cancel() {
                self.set_status(RunStatus::Stopped, "Перебор отменён");
                self.log("INFO", "Перебор отменён пользователем");
            }
            return;
        }

        working.sort_by(|a, b| b.1.score().cmp(&a.1.score()));
        // Лучшая частичная: сначала прошедшие все критичные проверки (Discord/YouTube),
        // затем проверенные полным прогоном, затем по доле успешных целей и оценке.
        partial.sort_by(|a, b| {
            let key = |x: &(Strategy, Report, bool)| {
                (
                    x.1.critical_ok(),
                    x.2,
                    (x.1.success_rate() * 1_000_000.0) as i64,
                    x.1.score(),
                )
            };
            key(b).cmp(&key(a))
        });

        for (strategy, report) in &working {
            self.log(
                "INFO",
                &format!(
                    "Закрепляю стратегию: {} ({})",
                    strategy.name,
                    report.summary()
                ),
            );
            self.kill_all_now("фиксация стратегии");
            if self.try_strategy(strategy, true, false) {
                self.log("INFO", &format!("Выбрана стратегия: {}", strategy.name));
                self.log(
                    "INFO",
                    &format!("Закреплена стратегия: {} ({})", strategy.name, report.summary()),
                );
                self.notify(&format!("Выбрана стратегия: {}", strategy.name));
                if let Ok(mut st) = self.state.lock() {
                    st.last_benchmark_ok = Some(true);
                }
                return;
            }
            self.log(
                "WARN",
                &format!("Не удалось повторно запустить «{}»", strategy.name),
            );
        }

        // Пробуем до трёх лучших частичных кандидатов: если первый не запустился или
        // упал (например, winws2 завершился с 0xC0000142), берём следующего.
        for (strategy, report, _full) in partial.iter().take(3) {
            if self.quit.load(Ordering::SeqCst) || self.cancel() {
                return;
            }
            self.log(
                "WARN",
                &format!(
                    "Полностью рабочих нет. Пробую лучшую частичную: {} ({})",
                    strategy.name,
                    report.summary()
                ),
            );
            self.kill_all_now("частичная стратегия");
            if self.try_strategy(strategy, true, true) {
                self.set_status(
                    RunStatus::Error,
                    &format!("Стратегия «{}» работает не полностью", strategy.name),
                );
                self.log(
                    "WARN",
                    &format!("Запущена лучшая частичная стратегия: {}", strategy.name),
                );
                self.notify(&format!(
                    "Ни одна стратегия не прошла полностью. Запущена лучшая частичная: {}",
                    strategy.name
                ));
                let _ = reason;
                if let Ok(mut st) = self.state.lock() {
                    st.last_benchmark_ok = Some(true);
                }
                return;
            }
        }

        self.log("ERROR", "Ни одна стратегия не заработала");
        self.set_status(
            RunStatus::Error,
            "Ни одна стратегия не работает. Повтор через 90 секунд",
        );
        self.notify("Не удалось подобрать рабочую стратегию. Проверьте интернет и права администратора.");
        self.retry_at = Some(Instant::now() + Duration::from_secs(90));
        if let Ok(mut st) = self.state.lock() {
            st.last_benchmark_ok = Some(false);
        }
    }

    // ------------------------------------------------------- switch / reconnect

    fn switch(&mut self, key: &str) {
        let Some(strategy) = self.strategies.iter().find(|s| s.key == key).cloned() else {
            self.log("ERROR", &format!("Стратегия не найдена: {}", key));
            return;
        };
        if !strategy.valid() {
            self.log(
                "ERROR",
                &format!(
                    "Стратегия «{}» невалидна: {}",
                    strategy.name,
                    strategy.validation_errors.join("; ")
                ),
            );
            return;
        }
        self.set_status(RunStatus::Testing, &format!("Запуск «{}»", strategy.name));
        self.kill_all_now("ручной выбор");
        if !self.start_winws(&strategy) {
            self.set_status(
                RunStatus::Error,
                &format!("Не удалось запустить «{}»", strategy.name),
            );
            return;
        }
        let bench_wait = self.config.settings.bench_wait;
        if !self.sleep_interruptible(bench_wait) {
            self.stop_winws();
            if self.cancel() {
                self.set_status(RunStatus::Stopped, "Остановлено");
            }
            return;
        }
        if !self.is_running() {
            let code = self.poll_code();
            let error = format!(
                "winws завершился (код {})",
                code.map(|c| c.to_string())
                    .unwrap_or_else(|| "?".to_string())
            );
            self.log("ERROR", &format!("{}: {}", strategy.name, error));
            self.record_start_failure(&strategy, &error);
            self.set_status(
                RunStatus::Error,
                &format!("«{}» завершилась сразу после запуска", strategy.name),
            );
            return;
        }
        let settings = self.config.settings.clone();
        let report = probes::check_targets(
            self.root.as_deref(),
            settings.request_timeout,
            true,
            settings.extra_services,
        );
        let ok = report.ok(settings.min_success_rate);
        self.record(&strategy, &report, ok);
        self.publish_coverage(&report, true);
        self.activate(&strategy, if ok { Some(&report) } else { None });
        if ok {
            self.log(
                "INFO",
                &format!("Вручную выбрана рабочая стратегия: {}", strategy.name),
            );
            self.notify(&format!("Выбрана стратегия: {}", strategy.name));
        } else {
            self.set_status(
                RunStatus::Error,
                &format!(
                    "«{}» запущена, но проверка не пройдена ({})",
                    strategy.name,
                    report.summary()
                ),
            );
            self.log(
                "WARN",
                &format!(
                    "Стратегия {} запущена, но проверка не пройдена: {}{}",
                    strategy.name,
                    report.summary(),
                    failure_brief(&report)
                ),
            );
            self.notify(&format!(
                "«{}» запущена, но проверка не пройдена",
                strategy.name
            ));
        }
    }

    fn reconnect(&mut self) {
        let strategy = self.current.clone().or_else(|| {
            self.strategies
                .iter()
                .find(|s| s.key == self.config.last_strategy)
                .cloned()
        });
        let Some(strategy) = strategy else {
            let quick = self.config.settings.quick_search;
            self.benchmark(quick, "переподключение");
            return;
        };
        self.log(
            "INFO",
            &format!("Переподключение стратегии: {}", strategy.name),
        );
        self.set_status(
            RunStatus::Reconnecting,
            &format!("Перезапуск «{}»", strategy.name),
        );
        self.kill_all_now("переподключение");
        if self.try_strategy(&strategy, true, false) {
            return;
        }
        self.log(
            "WARN",
            "Переподключение не удалось — переключаюсь на другую стратегию",
        );
        self.handle_failure("Не удалось переподключить текущую стратегию");
    }

    fn stop_manual(&mut self) {
        self.log("INFO", "Обход остановлен пользователем");
        self.stop_winws();
        self.current = None;
        self.retry_at = None;
        if let Ok(mut st) = self.state.lock() {
            st.current = None;
            st.progress = None;
        }
        self.set_status(RunStatus::Stopped, "Обход остановлен вручную");
        self.notify("Обход остановлен");
    }

    // ---------------------------------------------------------------- watchdog

    fn maybe_watchdog(&mut self) {
        let interval = self.config.settings.check_interval.max(10);
        if self.last_watchdog_tick.elapsed() < Duration::from_secs(interval) {
            return;
        }
        self.last_watchdog_tick = Instant::now();
        self.refresh_derived_state();
        if self.last_log_prune.elapsed() > Duration::from_secs(6 * 3600) {
            self.prune_logs();
        }
        if !self.config.settings.watchdog_enabled {
            return;
        }
        if self.python_running {
            return;
        }
        if self.root.is_none() || self.strategies.is_empty() {
            return;
        }
        if matches!(
            self.status,
            RunStatus::Stopped
                | RunStatus::Testing
                | RunStatus::Starting
                | RunStatus::Idle
        ) {
            return;
        }
        self.set_busy(true);
        self.set_busy_label("Проверка watchdog…");
        self.watchdog();
        self.set_busy(false);
    }

    fn watchdog(&mut self) {
        let settings = self.config.settings.clone();
        if let Some(retry) = self.retry_at {
            if Instant::now() < retry {
                return;
            }
            self.retry_at = None;
            self.log("INFO", "Повторная попытка подбора стратегии");
            self.benchmark(false, "повтор после сбоя");
            return;
        }
        if !probes::base_internet_ok(2.0, 4.0) {
            if self.status != RunStatus::NoInternet {
                self.log("WARN", "Базовый интернет недоступен — обход не трогаю");
                self.set_status(
                    RunStatus::NoInternet,
                    "Нет доступа к интернету. Проверьте Wi-Fi/кабель.",
                );
            }
            self.fail_streak = 0;
            return;
        }
        if self.current.is_none() {
            self.log("INFO", "Нет активной стратегии — запускаю подбор");
            self.benchmark(settings.quick_search, "нет активной стратегии");
            return;
        }
        if !self.is_running() {
            self.log("WARN", "winws2 не запущен — перезапускаю стратегию");
            self.set_status(RunStatus::Reconnecting, "Процесс обхода завершился");
            self.handle_failure("winws2 неожиданно завершился");
            return;
        }

        self.watchdog_round += 1;
        let full = self.watchdog_round % 5 == 0;
        let report = probes::check_targets(
            self.root.as_deref(),
            settings.request_timeout,
            full,
            full && settings.extra_services,
        );
        self.publish_coverage(&report, true);

        if full {
            self.log(
                "DEBUG",
                &format!("Плановая полная проверка: {}", report.summary()),
            );
            let video_failed = report
                .results
                .iter()
                .any(|item| item.name.starts_with("YouTube Video") && !item.ok);
            if video_failed {
                self.video_fail_streak += 1;
                self.log(
                    "WARN",
                    &format!("Видео YouTube не загружается ({}/2)", self.video_fail_streak),
                );
                if self.video_fail_streak >= 2 {
                    self.video_fail_streak = 0;
                    self.fail_streak = 0;
                    self.set_status(
                        RunStatus::Reconnecting,
                        "Видео YouTube не работает — ищу другую стратегию",
                    );
                    self.handle_failure("видео YouTube недоступно");
                    return;
                }
            } else {
                self.video_fail_streak = 0;
            }
        }

        if report.ok(settings.min_success_rate) {
            if self.fail_streak > 0 {
                self.log("INFO", "Соединение восстановилось");
            }
            self.fail_streak = 0;
            let note = {
                let missing = report.missing_services();
                if missing.is_empty() {
                    String::new()
                } else {
                    format!(" · нет: {}", missing.join(", "))
                }
            };
            self.set_status(
                RunStatus::Active,
                &format!("Обход работает · {}{}", report.summary(), note),
            );
            return;
        }
        self.fail_streak += 1;
        self.log(
            "WARN",
            &format!(
                "Проверка целей не пройдена ({}/{}): {}{}",
                self.fail_streak,
                settings.fail_threshold,
                report.summary(),
                failure_brief(&report)
            ),
        );
        if self.fail_streak >= settings.fail_threshold {
            self.fail_streak = 0;
            self.handle_failure("Целевые ресурсы недоступны при рабочем интернете");
        } else {
            self.set_status(
                RunStatus::Reconnecting,
                &format!(
                    "Проверка не пройдена ({}/{})",
                    self.fail_streak, settings.fail_threshold
                ),
            );
        }
    }

    fn handle_failure(&mut self, reason: &str) {
        if self.quit.load(Ordering::SeqCst) {
            return;
        }
        if self.last_switch_at.elapsed() < Duration::from_secs(60) {
            self.log(
                "WARN",
                "Переключение отложено на минуту: недавно уже меняли стратегию",
            );
            self.retry_at = Some(Instant::now() + Duration::from_secs(60));
            return;
        }
        self.log("WARN", &format!("Сбой обхода: {}", reason));
        self.set_status(RunStatus::Reconnecting, "Ищу лучшую рабочую стратегию…");
        let current = self.current.clone();
        let current_key = current.as_ref().map(|s| s.key.clone());
        if let Some(cur) = &current {
            self.record_start_failure(cur, reason);
            self.log(
                "WARN",
                &format!(
                    "Стратегия «{}» исключена из рейтинга до следующей удачной проверки",
                    cur.name
                ),
            );
        }
        self.kill_all_now("сбой соединения");

        let mut entries: Vec<(String, i64)> = self
            .config
            .ratings
            .iter()
            .filter(|(k, v)| v.ok && Some(k.as_str()) != current_key.as_deref())
            .map(|(k, v)| (k.clone(), v.score.unwrap_or(0)))
            .collect();
        entries.sort_by(|a, b| b.1.cmp(&a.1));
        let mut ranked: Vec<(Strategy, i64)> = Vec::new();
        for (key, score) in entries {
            if let Some(s) = self
                .strategies
                .iter()
                .find(|s| s.key == key && s.valid())
            {
                ranked.push((s.clone(), score));
            }
        }
        for (strategy, score) in &ranked {
            if self.quit.load(Ordering::SeqCst) || self.cancel() {
                return;
            }
            self.log(
                "INFO",
                &format!(
                    "Пробую лучшую сохранённую стратегию: {} (оценка {})",
                    strategy.name, score
                ),
            );
            if self.try_strategy(strategy, true, false) {
                self.log(
                    "INFO",
                    &format!("Обход восстановлен на стратегии «{}»", strategy.name),
                );
                self.notify(&format!("Обход восстановлен: {}", strategy.name));
                return;
            }
        }
        if !ranked.is_empty() {
            self.log(
                "WARN",
                "Сохранённые стратегии не отвечают — полный перебор",
            );
        } else {
            self.log(
                "INFO",
                "Сохранённых резервных стратегий нет — полный перебор",
            );
        }
        self.benchmark(false, "после сбоя");
    }

    // ---------------------------------------------------------------- updates

    fn check_updates(&mut self, manual: bool) {
        let mut info = UpdateInfo {
            checked: true,
            ..Default::default()
        };
        self.log("INFO", "Проверка обновлений zapret на GitHub…");
        let local = self.zapret_version.clone();
        match updater::fetch_latest() {
            Ok(release) => {
                self.config.last_update_check =
                    Local::now().format("%Y-%m-%dT%H:%M:%S").to_string();
                info.zapret_tag = release.tag.clone();
                if updater::is_newer(&release.tag, &local) {
                    info.zapret_newer = true;
                    self.latest_zapret = Some(release.clone());
                    self.log(
                        "INFO",
                        &format!(
                            "Доступно обновление zapret: {} → {} ({})",
                            if local.is_empty() { "—" } else { &local },
                            release.tag,
                            release.page_url
                        ),
                    );
                    self.notify(&format!("Доступно обновление zapret {}", release.tag));
                } else {
                    self.latest_zapret = None;
                    self.log(
                        "INFO",
                        &format!(
                            "Обновлений zapret нет: установлена {}, на GitHub {}",
                            if local.is_empty() { "неизвестно" } else { &local },
                            release.tag
                        ),
                    );
                    if manual {
                        self.notify(&format!(
                            "Обновлений нет: zapret {} — последняя версия",
                            release.tag
                        ));
                    }
                }
            }
            Err(e) => {
                info.zapret_error = e.clone();
                self.log("WARN", &format!("Проверка обновлений zapret не удалась: {}", e));
                if manual {
                    self.notify("Не удалось проверить обновления zapret");
                }
            }
        }
        let _ = self.config.save(&self.config_path);

        self.log("INFO", "Проверка обновлений менеджера на GitHub…");
        match selfupdate::fetch_latest() {
            Ok(release) => {
                info.manager_tag = release.tag.clone();
                if updater::is_newer(&release.tag, paths::APP_VERSION) {
                    info.manager_newer = true;
                    self.log(
                        "INFO",
                        &format!(
                            "Доступно обновление менеджера: {} → {}",
                            paths::APP_VERSION,
                            release.tag
                        ),
                    );
                    self.manager_release = Some(release);
                } else {
                    self.manager_release = None;
                    self.log(
                        "INFO",
                        &format!(
                            "Менеджер обновлён: {} (на GitHub {})",
                            paths::APP_VERSION, release.tag
                        ),
                    );
                }
            }
            Err(e) => {
                info.manager_error = e.clone();
                self.manager_release = None;
                self.log("WARN", &format!("Обновление менеджера: {}", e));
            }
        }
        if let Ok(mut st) = self.state.lock() {
            st.update_info = Some(info.clone());
        }
        self.refresh_derived_state();

        if info.zapret_newer && self.config.settings.auto_update && self.latest_zapret.is_some() {
            self.log(
                "INFO",
                "Автообновление включено — устанавливаю без подтверждения",
            );
            self.install_zapret_update(None);
        }
    }

    fn install_zapret_update(&mut self, _tag: Option<String>) {
        let Some(root) = self.root.clone() else {
            self.log("WARN", "Обновление: папка zapret не найдена");
            return;
        };
        let release = match self.latest_zapret.clone() {
            Some(r) => r,
            None => match updater::fetch_latest() {
                Ok(r) => {
                    if !updater::is_newer(&r.tag, &self.zapret_version) {
                        self.log(
                            "INFO",
                            &format!("Обновление не требуется: установлена {}", self.zapret_version),
                        );
                        return;
                    }
                    r
                }
                Err(e) => {
                    self.log("ERROR", &format!("Обновление: {}", e));
                    self.notify("Обновление zapret не удалось");
                    return;
                }
            },
        };
        if !updater::is_newer(&release.tag, &self.zapret_version) {
            self.log(
                "INFO",
                &format!("Обновление не требуется: установлена {}", self.zapret_version),
            );
            return;
        }
        self.reset_cancel();
        self.set_status(
            RunStatus::Testing,
            &format!("Обновление zapret до {}…", release.tag),
        );
        self.log(
            "INFO",
            &format!("Обновление zapret до {}: останавливаю winws", release.tag),
        );
        self.kill_all_now("обновление zapret");
        sleep(Duration::from_secs(1));

        let temp_dir = util::unique_temp_dir("update");
        let mut backup: Option<PathBuf> = None;
        let state_for_progress = self.state.clone();
        let zip_url = release.zip_url.clone();
        let tag = release.tag.clone();
        let install_result: Result<(), String> = (|| {
            let archive = temp_dir.join(format!("zapret-{}.zip", tag));
            let mut prog = progress_closure(state_for_progress, format!("zapret {}", tag));
            self.log("INFO", &format!("Скачивание zapret {}: {}", tag, zip_url));
            updater::download(&release, &archive, &mut prog)?;
            let source = updater::extract(&archive, &temp_dir.join("src"))?;
            let (bk, messages) = updater::install_release(&root, &source, &paths::backups_dir())?;
            backup = Some(bk);
            for m in messages {
                self.log("INFO", &m);
            }
            Ok(())
        })();
        self.clear_download();
        util::remove_dir_quiet(&temp_dir);

        if let Err(e) = install_result {
            let cancelled = e.contains("отменено");
            self.log(
                if cancelled { "WARN" } else { "ERROR" },
                &format!("Обновление не установлено: {}", e),
            );
            self.set_status(
                RunStatus::Error,
                &format!("Обновление не установлено: {}", e),
            );
            self.notify("Обновление zapret не установлено");
            let last = self
                .strategies
                .iter()
                .find(|s| s.key == self.config.last_strategy)
                .cloned();
            if let Some(last) = last {
                self.kill_all_now("восстановление после ошибки обновления");
                let _ = self.try_strategy(&last, true, false);
            }
            self.reset_cancel();
            return;
        }

        self.zapret_version = release.tag.clone();
        self.config.zapret_version = release.tag.clone();
        self.latest_zapret = None;
        let _ = self.config.save(&self.config_path);
        if let Ok(mut st) = self.state.lock() {
            st.zapret_version = release.tag.clone();
            if let Some(info) = st.update_info.as_mut() {
                info.zapret_newer = false;
                info.zapret_tag = release.tag.clone();
            }
        }
        self.current = None;
        self.fail_streak = 0;
        if let Ok(mut st) = self.state.lock() {
            st.current = None;
        }
        self.rescan(false);
        self.apply_lists_to_root(true);
        self.log("INFO", &format!("zapret обновлён до {}", release.tag));
        self.notify(&format!("zapret обновлён до {}", release.tag));

        let backup_path = backup.clone();
        let quick = self.config.settings.quick_search;
        self.benchmark(quick, &format!("обновление {}", release.tag));
        let bench_ok: Option<bool> = self
            .state
            .lock()
            .ok()
            .and_then(|st| st.last_benchmark_ok);
        if bench_ok == Some(false)
            && backup_path.is_some()
            && self.config.settings.auto_rollback
            && !self.cancel()
            && !self.quit.load(Ordering::SeqCst)
        {
            self.log(
                "WARN",
                "Новая версия zapret не дала рабочих стратегий — откатываю",
            );
            self.rollback_zapret(backup_path.unwrap(), "новая версия не работает");
        }
        self.refresh_derived_state();
        self.reset_cancel();
    }

    fn rollback_zapret(&mut self, backup: PathBuf, reason: &str) {
        let Some(root) = self.root.clone() else {
            return;
        };
        self.kill_all_now("откат обновления");
        match updater::restore_backup(&root, &backup) {
            Ok(messages) => {
                for m in messages {
                    self.log("INFO", &m);
                }
            }
            Err(e) => {
                self.log("ERROR", &format!("Авто-откат не удался: {}", e));
                return;
            }
        }
        let detected = updater::detect_local_version(&root);
        if !detected.is_empty() {
            self.zapret_version = detected.clone();
            self.config.zapret_version = detected;
            let _ = self.config.save(&self.config_path);
        }
        self.current = None;
        if let Ok(mut st) = self.state.lock() {
            st.current = None;
            st.zapret_version = self.zapret_version.clone();
        }
        self.rescan(false);
        self.apply_lists_to_root(true);
        self.log("WARN", &format!("Выполнен откат zapret: {}", reason));
        self.notify("Обновление zapret откатено: новая версия не работала");
        let last = self
            .strategies
            .iter()
            .find(|s| s.key == self.config.last_strategy && s.valid())
            .cloned();
        if let Some(last) = last {
            let _ = self.try_strategy(&last, true, false);
        }
    }

    fn restore_backup_cmd(&mut self, backup: &str) {
        let Some(root) = self.root.clone() else {
            self.log("WARN", "Восстановление: папка zapret не найдена");
            return;
        };
        let backup_path = PathBuf::from(backup);
        self.log(
            "INFO",
            &format!("Восстановление zapret из {}", backup_path.display()),
        );
        self.kill_all_now("восстановление резервной копии");
        sleep(Duration::from_millis(500));
        match updater::restore_backup(&root, &backup_path) {
            Ok(messages) => {
                for m in messages {
                    self.log("INFO", &m);
                }
            }
            Err(e) => {
                self.log("ERROR", &format!("Восстановление не удалось: {}", e));
                self.notify("Восстановление резервной копии не удалось");
                self.refresh_derived_state();
                return;
            }
        }
        let detected = updater::detect_local_version(&root);
        if !detected.is_empty() {
            self.zapret_version = detected.clone();
            self.config.zapret_version = detected;
            let _ = self.config.save(&self.config_path);
        }
        self.current = None;
        self.fail_streak = 0;
        if let Ok(mut st) = self.state.lock() {
            st.current = None;
            st.zapret_version = self.zapret_version.clone();
        }
        self.rescan(true);
        self.apply_lists_to_root(true);
        self.log("INFO", "Резервная копия восстановлена");
        self.notify("Резервная копия zapret восстановлена");
        let last = self
            .strategies
            .iter()
            .find(|s| s.key == self.config.last_strategy && s.valid())
            .cloned();
        if let Some(last) = last {
            self.log(
                "INFO",
                &format!("Запускаю стратегию после отката: {}", last.name),
            );
            if !self.try_strategy(&last, true, false) {
                self.notify("Резервная копия восстановлена, но стратегия не прошла проверку");
            }
        }
        self.refresh_derived_state();
    }

    fn install_manager_update(&mut self) {
        self.reset_cancel();
        let release = match self.manager_release.clone() {
            Some(r) => r,
            None => match selfupdate::fetch_latest() {
                Ok(r) => r,
                Err(e) => {
                    self.log("WARN", &format!("Обновление менеджера: {}", e));
                    self.notify("Обновление менеджера недоступно");
                    return;
                }
            },
        };
        if !updater::is_newer(&release.tag, paths::APP_VERSION) {
            self.log("INFO", "Обновление менеджера не требуется");
            self.notify("Обновление менеджера не требуется");
            return;
        }
        self.set_status(
            RunStatus::Testing,
            &format!("Обновление менеджера до {}…", release.tag),
        );
        let dest = paths::data_dir()
            .join("updates")
            .join(format!("ZapretManagerRS-{}.exe", release.tag));
        let state = self.state.clone();
        let mut prog = progress_closure(state, format!("менеджер {}", release.tag));
        let res = selfupdate::download(&release, &dest, &mut prog);
        self.clear_download();
        match res {
            Ok(()) => {
                let current = std::env::current_exe().unwrap_or_default();
                match selfupdate::launch_update(&dest, &current) {
                    Ok(()) => {
                        self.log("INFO", "Перезапуск для установки новой версии менеджера…");
                        if let Ok(mut st) = self.state.lock() {
                            st.exit_requested = true;
                        }
                    }
                    Err(e) => {
                        self.log("ERROR", &format!("Не удалось запустить обновление: {}", e));
                        self.notify("Ошибка обновления менеджера");
                    }
                }
            }
            Err(e) => {
                let cancelled = e.contains("отменено");
                self.log(
                    if cancelled { "WARN" } else { "ERROR" },
                    &format!("Не удалось скачать менеджер: {}", e),
                );
                self.notify("Ошибка загрузки обновления менеджера");
            }
        }
    }

    // ------------------------------------------------------------- diagnostics

    fn export_diagnostics(&mut self) {
        let dest = paths::exports_dir().join(format!(
            "ZapretManager-RS-diagnostics-{}.zip",
            util::now_stamp()
        ));
        let current_name = self
            .current
            .as_ref()
            .map(|s| s.name.clone())
            .unwrap_or_else(|| "нет".to_string());
        let notes: Vec<String> = vec![
            format!("статус: {:?}", self.status),
            format!("активная стратегия: {}", current_name),
            format!("Python-менеджер запущен: {}", self.python_running),
            format!("последняя проверка обновлений: {}", self.config.last_update_check),
            format!("менеджер обновлений: {}", paths::APP_VERSION),
        ];
        match diag::build_diagnostics(
            &dest,
            &self.config,
            self.root.as_deref(),
            &self.strategies,
            &self.zapret_version,
            &notes,
        ) {
            Ok(()) => {
                self.log("INFO", &format!("Диагностика сохранена: {}", dest.display()));
                self.notify("Диагностика сохранена");
                if let Ok(mut st) = self.state.lock() {
                    st.last_diagnostics = Some(dest.display().to_string());
                }
                let dir = paths::exports_dir();
                paths::open_folder(&dir);
            }
            Err(e) => {
                self.log("ERROR", &format!("Диагностика: {}", e));
                self.notify("Не удалось собрать диагностику");
            }
        }
    }

    // ------------------------------------------------------------- BCU/Discord

    fn install_bcu(&mut self) {
        let release = bcu::fetch_portable();
        if bcu::is_installed() {
            let current = bcu::installed_version();
            if !current.is_empty() && !updater::is_newer(&release.tag, &current) {
                self.log("INFO", &format!("BCU уже последней версии ({})", current));
                self.notify("BCU уже последней версии");
                self.refresh_derived_state();
                self.reset_cancel();
                return;
            }
            self.log("INFO", &format!(
                "BCU: обновление {} → {} ({}, {:.0} МБ)",
                current,
                release.tag,
                release.asset_name,
                release.size as f64 / 1048576.0
            ));
        } else {
            self.log("INFO", &format!(
                "BCU: {} ({}, {:.0} МБ)",
                release.tag,
                release.asset_name,
                release.size as f64 / 1048576.0
            ));
        }
        let state = self.state.clone();
        let mut prog = progress_closure(state, format!("BCU {}", release.tag));
        let result = bcu::install(Some(release), &mut prog);
        self.clear_download();
        match result {
            Ok((target, tag, details)) => {
                self.log(
                    "INFO",
                    &format!("BCU установлен: {} ({})", tag, target.display()),
                );
                self.log("DEBUG", &format!("BCU архив: {}", details));
                self.notify("Bulk Crap Uninstaller установлен");
            }
            Err(e) => {
                let cancelled = e.contains("отменено");
                self.log(
                    if cancelled { "WARN" } else { "ERROR" },
                    &format!("BCU: {}", e),
                );
                self.notify(if cancelled {
                    "Скачивание BCU отменено"
                } else {
                    "BCU: ошибка установки"
                });
            }
        }
        self.refresh_derived_state();
        self.reset_cancel();
    }

    fn remove_bcu(&mut self) {
        let removed = bcu::remove();
        if removed.is_empty() {
            self.log("WARN", "BCU: папка не найдена");
        } else {
            self.log(
                "INFO",
                &format!(
                    "BCU удалён: {}",
                    removed
                        .iter()
                        .map(|p| p.display().to_string())
                        .collect::<Vec<_>>()
                        .join("; ")
                ),
            );
            self.notify("Bulk Crap Uninstaller удалён");
        }
        self.refresh_derived_state();
    }

    fn launch_bcu(&mut self) {
        match bcu::launch() {
            Ok(()) => self.log("INFO", "BCU запущен"),
            Err(e) => {
                self.log("ERROR", &format!("BCU: {}", e));
                self.notify(&format!("BCU: {}", e));
            }
        }
    }

    fn install_discord(&mut self) {
        if discord::is_installed() {
            self.log("INFO", "Discord уже установлен");
            self.notify("Discord уже установлен");
            self.refresh_derived_state();
            return;
        }
        self.log("INFO", "Discord: скачивание официального установщика…");
        let state = self.state.clone();
        let mut prog = progress_closure(state, "Discord".to_string());
        let cancel = cancel_closure(&self.state);
        let result = discord::install(&mut prog, &cancel);
        self.clear_download();
        match result {
            Ok(exe) => {
                self.log("INFO", &format!("Discord установлен: {}", exe.display()));
                self.notify("Discord установлен");
            }
            Err(e) => {
                let cancelled = e.contains("отменено");
                self.log(
                    if cancelled { "WARN" } else { "ERROR" },
                    &format!("Discord: {}", e),
                );
                self.notify(if cancelled {
                    "Установка Discord отменена"
                } else {
                    "Discord: ошибка установки"
                });
            }
        }
        self.refresh_derived_state();
        self.reset_cancel();
    }

    fn launch_discord(&mut self) {
        match discord::launch() {
            Ok(()) => {
                self.log("INFO", "Discord запущен");
                self.notify("Discord запущен");
            }
            Err(e) => {
                self.log("ERROR", &format!("Discord: {}", e));
                self.notify(&format!("Discord: {}", e));
            }
        }
    }

    // -------------------------------------------------------------- main loop

    fn run(&mut self, rx: Receiver<Cmd>) {
        self.log(
            "INFO",
            &format!("Zapret Manager RS {} · запуск", paths::APP_VERSION),
        );
        if self.migrated {
            self.log(
                "INFO",
                "Настройки/рейтинги/последняя стратегия импортированы или дополнены из Python-версии Zapret Manager",
            );
        }
        self.reset_cancel();
        self.do_startup();
        loop {
            if self.quit.load(Ordering::SeqCst) {
                break;
            }
            self.check_python_manager();
            match rx.recv_timeout(Duration::from_millis(300)) {
                Ok(Cmd::Quit) => break,
                Ok(cmd) => self.handle(cmd),
                Err(RecvTimeoutError::Timeout) => {
                    if self.started && !self.quit.load(Ordering::SeqCst) {
                        self.maybe_watchdog();
                    }
                }
                Err(RecvTimeoutError::Disconnected) => break,
            }
        }
        self.shutdown();
    }

    fn handle(&mut self, cmd: Cmd) {
        match cmd {
            Cmd::Quit => {}
            Cmd::Benchmark { quick } => {
                self.reset_cancel();
                self.set_busy(true);
                self.set_busy_label("");
                self.benchmark(quick, "вручную");
                self.set_busy(false);
            }
            Cmd::Switch(key) => {
                self.reset_cancel();
                self.set_busy(true);
                self.set_busy_label("");
                self.switch(&key);
                self.set_busy(false);
            }
            Cmd::Reconnect => {
                self.reset_cancel();
                self.set_busy(true);
                self.set_busy_label("");
                self.reconnect();
                self.set_busy(false);
            }
            Cmd::Stop => {
                self.reset_cancel();
                self.set_busy(true);
                self.stop_manual();
                self.set_busy(false);
            }
            Cmd::Rescan => {
                self.rescan(true);
                self.apply_settings_soft();
                self.refresh_derived_state();
            }
            Cmd::UpdateSettings(settings) => self.update_settings(settings),
            Cmd::ClosePythonManager => {
                self.set_busy(true);
                self.set_busy_label("Закрытие Python-менеджера…");
                self.close_python_manager();
                self.set_busy(false);
            }
            Cmd::CheckUpdates => {
                self.reset_cancel();
                self.set_busy(true);
                self.set_busy_label("Проверка обновлений…");
                self.check_updates(true);
                self.set_busy(false);
                self.clear_download();
            }
            Cmd::InstallZapretUpdate => {
                self.reset_cancel();
                self.set_busy(true);
                self.set_busy_label("Обновление zapret…");
                self.install_zapret_update(None);
                self.set_busy(false);
                self.clear_download();
            }
            Cmd::InstallManagerUpdate => {
                self.reset_cancel();
                self.set_busy(true);
                self.set_busy_label("Обновление менеджера…");
                self.install_manager_update();
                self.set_busy(false);
                self.clear_download();
            }
            Cmd::RestoreBackup(path) => {
                self.reset_cancel();
                self.set_busy(true);
                self.set_busy_label("Восстановление резервной копии…");
                self.restore_backup_cmd(&path);
                self.set_busy(false);
            }
            Cmd::ExportDiagnostics => {
                self.set_busy(true);
                self.set_busy_label("Сбор диагностики…");
                self.export_diagnostics();
                self.set_busy(false);
            }
            Cmd::InstallBcu => {
                self.reset_cancel();
                self.set_busy(true);
                self.set_busy_label("BCU: установка…");
                self.install_bcu();
                self.set_busy(false);
            }
            Cmd::RemoveBcu => {
                self.set_busy(true);
                self.set_busy_label("Удаление BCU…");
                self.remove_bcu();
                self.set_busy(false);
            }
            Cmd::LaunchBcu => self.launch_bcu(),
            Cmd::InstallDiscord => {
                self.reset_cancel();
                self.set_busy(true);
                self.set_busy_label("Discord: установка…");
                self.install_discord();
                self.set_busy(false);
            }
            Cmd::LaunchDiscord => self.launch_discord(),
            Cmd::Translate { url, options } => {
                self.reset_cancel();
                self.set_busy(true);
                self.set_busy_label("Перевод YouTube…");
                self.run_translate(&url, &options);
                self.set_busy(false);
            }
        }
    }

    fn shutdown(&mut self) {
        if let Some(w) = self.winws.as_mut() {
            w.close();
        }
        for (level, msg) in quic::apply(false) {
            self.log(level, &msg);
        }
        self.config.save(&self.config_path);
        self.log("INFO", "Приложение закрыто");
    }
}
