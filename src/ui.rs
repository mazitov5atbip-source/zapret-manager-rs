//! Интерфейс egui/eframe: статус, сервисы, стратегии, журнал, настройки,
//! «Мои адреса», обновления, Discord/BCU, трей.

use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use eframe::egui;
use egui::{Color32, RichText};

use crate::config::Settings;
use crate::controller::{Cmd, RunStatus, UiState};
use crate::lists::{is_core_service_domain, normalize_site};
use crate::paths;
use crate::player::Player;
use crate::translator::{self, TranslateOptions};

pub struct TraySignals {
    pub show: AtomicBool,
    pub quit: AtomicBool,
}

pub struct ManagerApp {
    state: Arc<Mutex<UiState>>,
    tx: Sender<Cmd>,
    quit: Arc<AtomicBool>,
    selected: Option<String>,
    show_settings: bool,
    settings_draft: Settings,
    show_sites: bool,
    sites_draft: Settings,
    site_input: String,
    exclude_input: String,
    sites_msg: Option<String>,
    show_updates: bool,
    show_tools: bool,
    show_translator: bool,
    tr_url: String,
    tr_engine: String,
    tr_model: String,
    tr_voice: String,
    tr_dub: bool,
    player: Option<Player>,
    player_loaded: Option<String>,
    player_init_error: Option<String>,
    player_fullscreen: bool,
    show_debug: bool,
    tray: Option<tray_icon::TrayIcon>,
    tray_signals: Arc<TraySignals>,
    last_tooltip: Option<String>,
    quitting: bool,
    hidden_to_tray: bool,
}

impl ManagerApp {
    pub fn new(
        cc: &eframe::CreationContext<'_>,
        state: Arc<Mutex<UiState>>,
        tx: Sender<Cmd>,
        quit: Arc<AtomicBool>,
    ) -> Self {
        install_fonts(&cc.egui_ctx);
        let draft = state.lock().map(|s| s.settings.clone()).unwrap_or_default();
        let tr_engine = draft.tr_engine.clone();
        let tr_model = draft.tr_model.clone();
        let tr_voice = draft.tr_voice.clone();
        let tr_dub = draft.tr_dub_file;
        let tr_url = String::new();
        let tray_signals = Arc::new(TraySignals {
            show: AtomicBool::new(false),
            quit: AtomicBool::new(false),
        });
        let tray = match build_tray(&cc.egui_ctx, tray_signals.clone()) {
            Ok(tray) => Some(tray),
            Err(err) => {
                if let Ok(mut st) = state.lock() {
                    st.logs.push(crate::controller::LogEntry {
                        time: chrono::Local::now().format("%H:%M:%S").to_string(),
                        level: "WARN".to_string(),
                        message: format!("Трей: не удалось создать иконку ({})", err),
                    });
                }
                None
            }
        };
        Self {
            state,
            tx,
            quit,
            selected: None,
            show_settings: false,
            settings_draft: draft.clone(),
            show_sites: false,
            sites_draft: draft,
            site_input: String::new(),
            exclude_input: String::new(),
            sites_msg: None,
            show_updates: false,
            show_tools: false,
            show_translator: std::env::args().any(|a| a == "--translator"),
            tr_url,
            tr_engine,
            tr_model,
            tr_voice,
            tr_dub,
            player: None,
            player_loaded: None,
            player_init_error: None,
            player_fullscreen: false,
            show_debug: false,
            tray,
            tray_signals,
            last_tooltip: None,
            quitting: false,
            hidden_to_tray: false,
        }
    }

    fn request_cancel(&self) {
        if let Ok(mut st) = self.state.lock() {
            st.cancel_requested = true;
        }
    }

    // ---------------------------------------------------------------- top bar

    fn top_ui(&mut self, ui: &mut egui::Ui, snap: &UiState) {
        let tip = format!("Zapret Manager RS — {}", status_style(snap.status).0);
        if self.last_tooltip.as_deref() != Some(tip.as_str()) {
            if let Some(tray) = &self.tray {
                let _ = tray.set_tooltip(Some(tip.as_str()));
            }
            self.last_tooltip = Some(tip);
        }

        ui.add_space(6.0);
        ui.horizontal(|ui| {
            ui.label(RichText::new("Zapret Manager RS").size(18.0).strong());
            ui.label(
                RichText::new(format!("v{} · Rust", paths::APP_VERSION))
                    .weak()
                    .size(12.0),
            );
            ui.separator();
            let (label, color) = status_style(snap.status);
            ui.label(RichText::new(format!("● {}", label)).color(color).strong());
            if snap.busy {
                ui.spinner();
            }
        });
        ui.add_space(2.0);
        ui.horizontal_wrapped(|ui| {
            ui.label(RichText::new(&snap.detail).size(13.0));
        });
        if let Some((text, at)) = &snap.notice {
            if at.elapsed() < Duration::from_secs(8) {
                ui.label(
                    RichText::new(format!("• {}", text))
                        .strong()
                        .color(Color32::from_rgb(40, 120, 200)),
                );
            }
        }
        if snap.python_running {
            ui.horizontal_wrapped(|ui| {
                ui.label(
                    RichText::new(
                        "Обнаружен запущенный Python-менеджер Zapret Manager — он конфликтует за winws2.",
                    )
                    .color(Color32::from_rgb(210, 130, 20))
                    .strong(),
                );
                if ui.button("Закрыть Python-менеджер").clicked() {
                    let _ = self.tx.send(Cmd::ClosePythonManager);
                }
            });
        }
        if snap.busy {
            ui.add_space(4.0);
            if let Some((index, total, name)) = &snap.progress {
                let frac = if *total > 0 {
                    *index as f32 / *total as f32
                } else {
                    0.0
                };
                ui.add(
                    egui::ProgressBar::new(frac)
                        .text(format!("{}/{} · {}", index, total, name)),
                );
            } else if let Some(tp) = &snap.translate_progress {
                let frac = tp.fraction.unwrap_or(0.0);
                ui.add(
                    egui::ProgressBar::new(frac)
                        .animate(tp.fraction.is_none())
                        .text(format!("{} — {}", tp.stage, tp.detail)),
                );
            } else if let Some(dl) = &snap.download {
                let frac = if dl.total > 0 {
                    (dl.received as f32 / dl.total as f32).clamp(0.0, 1.0)
                } else {
                    0.0
                };
                let text = if dl.total > 0 {
                    format!(
                        "{}: {:.1} / {:.1} МБ",
                        dl.label,
                        dl.received as f64 / 1048576.0,
                        dl.total as f64 / 1048576.0
                    )
                } else {
                    format!("{}: {:.1} МБ", dl.label, dl.received as f64 / 1048576.0)
                };
                ui.add(
                    egui::ProgressBar::new(frac)
                        .animate(dl.total == 0)
                        .text(text),
                );
            } else {
                let label = if snap.busy_label.is_empty() {
                    "Выполняется…".to_string()
                } else {
                    snap.busy_label.clone()
                };
                ui.add(egui::ProgressBar::new(0.0).animate(true).text(label));
            }
        }
        ui.add_space(4.0);
        ui.horizontal_wrapped(|ui| {
            if ui
                .selectable_label(self.show_settings, "Настройки")
                .clicked()
            {
                self.show_settings = !self.show_settings;
                if self.show_settings {
                    self.settings_draft = snap.settings.clone();
                }
            }
            if ui.selectable_label(self.show_sites, "Мои адреса").clicked() {
                self.show_sites = !self.show_sites;
                if self.show_sites {
                    self.sites_draft = snap.settings.clone();
                    self.sites_msg = None;
                    self.site_input.clear();
                    self.exclude_input.clear();
                }
            }
            if ui
                .selectable_label(self.show_updates, "Обновления")
                .clicked()
            {
                self.show_updates = !self.show_updates;
            }
            if ui
                .selectable_label(self.show_tools, "Discord и BCU")
                .clicked()
            {
                self.show_tools = !self.show_tools;
            }
            if ui
                .selectable_label(self.show_translator, "Переводчик YouTube")
                .clicked()
            {
                self.show_translator = !self.show_translator;
            }
            if ui
                .add_enabled(!snap.busy, egui::Button::new("Диагностика"))
                .clicked()
            {
                let _ = self.tx.send(Cmd::ExportDiagnostics);
            }
            ui.separator();
            ui.label(
                RichText::new(format!(
                    "zapret {}",
                    if snap.zapret_version.is_empty() {
                        "—"
                    } else {
                        snap.zapret_version.as_str()
                    }
                ))
                .weak()
                .size(11.5),
            );
            let zapret_status = if snap.update_info.as_ref().map(|i| i.zapret_newer).unwrap_or(false) {
                " · есть обновление"
            } else {
                ""
            };
            if !zapret_status.is_empty() {
                ui.label(
                    RichText::new(zapret_status)
                        .color(Color32::from_rgb(40, 150, 80))
                        .size(11.5),
                );
            }
        });
        ui.add_space(6.0);
    }

    // ----------------------------------------------------------------- sidebar

    fn side_ui(&mut self, ui: &mut egui::Ui, snap: &UiState) {
        ui.add_space(8.0);
        ui.label(RichText::new("ТЕКУЩАЯ СТРАТЕГИЯ").weak().size(11.0));
        let current_name = snap
            .current
            .as_ref()
            .and_then(|key| snap.strategies.iter().find(|s| &s.key == key))
            .map(|s| s.name.clone())
            .or_else(|| {
                if snap.last_strategy.is_empty() {
                    None
                } else {
                    Some(snap.last_strategy.clone())
                }
            });
        match current_name {
            Some(name) => {
                ui.label(RichText::new(name).size(15.0).strong());
            }
            None => {
                ui.label(RichText::new("не выбрана").weak());
            }
        }
        ui.add_space(10.0);

        ui.label(RichText::new("СЕРВИСЫ").weak().size(11.0));
        for (group, label) in [
            ("discord", "Discord"),
            ("youtube", "YouTube"),
            ("telegram", "Telegram"),
            ("whatsapp", "WhatsApp"),
            ("instagram", "Instagram"),
        ] {
            let color = match snap.coverage.get(group) {
                Some(true) => Color32::from_rgb(90, 200, 120),
                Some(false) => Color32::from_rgb(230, 100, 100),
                None => Color32::from_rgb(130, 135, 145),
            };
            ui.horizontal(|ui| {
                ui.label(RichText::new("●").color(color));
                ui.label(label);
            });
        }
        ui.add_space(10.0);
        ui.separator();
        ui.add_space(8.0);

        let width = ui.available_width();
        if snap.busy {
            if ui
                .add_sized(
                    [width, 34.0],
                    egui::Button::new(RichText::new("Отменить операцию").strong()),
                )
                .clicked()
            {
                self.request_cancel();
            }
            ui.add_space(4.0);
            ui.label(
                RichText::new("Идёт операция. Отмена остановит её (перебор, скачивание, обновление).")
                    .weak()
                    .size(11.0),
            );
        } else {
            if ui
                .add_sized(
                    [width, 34.0],
                    egui::Button::new(RichText::new("Подобрать стратегию").strong()),
                )
                .clicked()
            {
                let _ = self.tx.send(Cmd::Benchmark {
                    quick: snap.settings.quick_search,
                });
            }
            ui.label(
                RichText::new(format!(
                    "Режим: {}",
                    if snap.settings.quick_search {
                        "быстрый"
                    } else {
                        "полный"
                    }
                ))
                .weak()
                .size(11.0),
            );
            ui.add_space(4.0);
            let can_reconnect = snap.current.is_some() || !snap.last_strategy.is_empty();
            if ui
                .add_enabled(
                    can_reconnect && !snap.python_running,
                    egui::Button::new("Переподключить").min_size(egui::vec2(width, 30.0)),
                )
                .clicked()
            {
                let _ = self.tx.send(Cmd::Reconnect);
            }
            if ui
                .add_enabled(
                    snap.current.is_some(),
                    egui::Button::new("Остановить обход").min_size(egui::vec2(width, 30.0)),
                )
                .clicked()
            {
                let _ = self.tx.send(Cmd::Stop);
            }
            ui.add_space(8.0);
            if ui
                .add(
                    egui::Button::new("Пересканировать стратегии")
                        .min_size(egui::vec2(width, 30.0)),
                )
                .clicked()
            {
                let _ = self.tx.send(Cmd::Rescan);
            }
        }

        ui.add_space(10.0);
        ui.separator();
        ui.add_space(6.0);
        if let Some(root) = &snap.root {
            if ui.button("Открыть папку zapret").clicked() {
                paths::open_folder(root);
            }
        }
        if ui.button("Открыть папку логов").clicked() {
            paths::open_folder(&paths::logs_dir());
        }
        if ui.button("Открыть папку настроек").clicked() {
            paths::open_folder(&paths::data_dir());
        }

        if let Some(selected) = &self.selected {
            if let Some(strategy) = snap.strategies.iter().find(|s| &s.key == selected) {
                ui.add_space(8.0);
                ui.separator();
                ui.add_space(4.0);
                ui.label(
                    RichText::new(format!("Выбрано: {}", strategy.name))
                        .weak()
                        .size(11.0),
                );
                if ui
                    .add_enabled(
                        !snap.busy && strategy.valid() && !snap.python_running,
                        egui::Button::new("Запустить выбранную")
                            .min_size(egui::vec2(width, 30.0)),
                    )
                    .clicked()
                {
                    let _ = self.tx.send(Cmd::Switch(strategy.key.clone()));
                }
            }
        }
        ui.add_space(8.0);
    }

    // ------------------------------------------------------------------ centre

    fn central_ui(&mut self, ui: &mut egui::Ui, snap: &UiState) {
        ui.add_space(6.0);
        ui.horizontal(|ui| {
            ui.label(RichText::new("Стратегии").size(16.0).strong());
            ui.label(
                RichText::new(format!("general*.bat: {}", snap.strategies.len()))
                    .weak()
                    .size(12.0),
            );
        });
        if snap.strategies.is_empty() {
            ui.add_space(12.0);
            ui.label(
                "Стратегии не найдены. Проверьте, что папка zapret лежит рядом с exe \
или на Рабочем столе, и нажмите «Пересканировать стратегии».",
            );
            return;
        }
        if !snap.warnings.is_empty() {
            ui.collapsing(
                format!("Предупреждения сканирования ({})", snap.warnings.len()),
                |ui| {
                    for w in &snap.warnings {
                        ui.label(
                            RichText::new(w)
                                .size(11.5)
                                .color(Color32::from_rgb(235, 190, 90)),
                        );
                    }
                },
            );
        }
        ui.add_space(4.0);

        let cur_key = snap.current.clone().or_else(|| {
            if snap.last_strategy.is_empty() {
                None
            } else {
                Some(snap.last_strategy.clone())
            }
        });
        let mut rows: Vec<&crate::strategies::Strategy> = snap.strategies.iter().collect();
        rows.sort_by(|a, b| {
            let ra = snap.ratings.get(&a.key);
            let rb = snap.ratings.get(&b.key);
            let ka = (
                if Some(&a.key) == cur_key.as_ref() { 1 } else { 0 },
                if ra.map(|r| r.ok).unwrap_or(false) { 1 } else { 0 },
                ra.map(|r| r.tested_at.clone()).unwrap_or_default(),
                a.name.to_lowercase(),
            );
            let kb = (
                if Some(&b.key) == cur_key.as_ref() { 1 } else { 0 },
                if rb.map(|r| r.ok).unwrap_or(false) { 1 } else { 0 },
                rb.map(|r| r.tested_at.clone()).unwrap_or_default(),
                b.name.to_lowercase(),
            );
            kb.cmp(&ka)
        });

        egui::ScrollArea::vertical()
            .id_salt("strategies_scroll")
            .auto_shrink([false; 2])
            .show(ui, |ui| {
                egui::Grid::new("strategies_grid")
                    .num_columns(6)
                    .striped(true)
                    .spacing([14.0, 5.0])
                    .show(ui, |ui| {
                        ui.strong("Стратегия");
                        ui.strong("Успех");
                        ui.strong("Ср. мс");
                        ui.strong("Оценка");
                        ui.strong("Проверена");
                        ui.strong("");
                        ui.end_row();

                        for strategy in &rows {
                            let rating = snap.ratings.get(&strategy.key);
                            let is_cur = snap.current.is_some()
                                && snap.current.as_deref() == Some(strategy.key.as_str());
                            let is_sel =
                                self.selected.as_deref() == Some(strategy.key.as_str());
                            let dot_color = if is_cur {
                                Color32::from_rgb(90, 200, 120)
                            } else {
                                match rating {
                                    Some(r) if r.ok => Color32::from_rgb(90, 200, 120),
                                    Some(_) => Color32::from_rgb(230, 100, 100),
                                    None => Color32::from_rgb(130, 135, 145),
                                }
                            };
                            let hover = if !strategy.validation_errors.is_empty() {
                                format!(
                                    "Невалидна: {}",
                                    strategy.validation_errors.join("; ")
                                )
                            } else if let Some(r) = rating {
                                if r.error.is_empty() {
                                    strategy.preview()
                                } else {
                                    r.error.clone()
                                }
                            } else {
                                strategy.preview()
                            };

                            ui.horizontal(|ui| {
                                ui.label(RichText::new("●").color(dot_color));
                                let mut text = RichText::new(&strategy.name);
                                if is_cur {
                                    text = text.strong();
                                }
                                if !strategy.valid() {
                                    text = text.color(Color32::from_rgb(215, 170, 90));
                                }
                                if ui
                                    .selectable_label(is_sel, text)
                                    .on_hover_text(hover)
                                    .clicked()
                                {
                                    self.selected = Some(strategy.key.clone());
                                }
                            });

                            let (success, succ_color) = match rating {
                                Some(r) => (
                                    format!("{:.0}%", r.success_rate.unwrap_or(0.0) * 100.0),
                                    if r.ok {
                                        Color32::from_rgb(40, 160, 85)
                                    } else {
                                        Color32::from_rgb(215, 90, 80)
                                    },
                                ),
                                None => ("—".to_string(), Color32::from_rgb(140, 145, 155)),
                            };
                            ui.label(RichText::new(success).color(succ_color));
                            let avg = rating
                                .and_then(|r| r.avg_ms)
                                .map(|v| v.to_string())
                                .unwrap_or_else(|| "—".to_string());
                            ui.label(avg);
                            let score = rating
                                .and_then(|r| r.score)
                                .map(|v| v.to_string())
                                .unwrap_or_else(|| "—".to_string());
                            ui.label(score);
                            let when = rating
                                .map(|r| short_time(&r.tested_at))
                                .unwrap_or_else(|| "—".to_string());
                            ui.label(RichText::new(when).weak());
                            if ui
                                .add_enabled(
                                    !snap.busy && strategy.valid() && !snap.python_running,
                                    egui::Button::new("Запустить"),
                                )
                                .clicked()
                            {
                                self.selected = Some(strategy.key.clone());
                                let _ = self.tx.send(Cmd::Switch(strategy.key.clone()));
                            }
                            ui.end_row();
                        }
                    });
            });
    }

    // ------------------------------------------------------------------ logs

    fn log_ui(&mut self, ui: &mut egui::Ui, snap: &UiState) {
        ui.add_space(4.0);
        ui.horizontal(|ui| {
            ui.label(RichText::new("Журнал").strong());
            ui.checkbox(&mut self.show_debug, "DEBUG");
            ui.label(
                RichText::new("logs\\manager-YYYYMMDD.log")
                    .weak()
                    .size(11.0),
            );
        });
        ui.separator();
        egui::ScrollArea::vertical()
            .id_salt("log_scroll")
            .stick_to_bottom(true)
            .auto_shrink([false; 2])
            .show(ui, |ui| {
                for entry in &snap.logs {
                    if !self.show_debug && entry.level == "DEBUG" {
                        continue;
                    }
                    let color = match entry.level.as_str() {
                        "ERROR" => Color32::from_rgb(220, 80, 80),
                        "WARN" => Color32::from_rgb(190, 130, 20),
                        "DEBUG" => Color32::from_rgb(140, 145, 155),
                        _ => Color32::from_rgb(70, 80, 95),
                    };
                    ui.horizontal_wrapped(|ui| {
                        ui.spacing_mut().item_spacing.x = 6.0;
                        ui.label(
                            RichText::new(format!("{} [{}]", entry.time, entry.level))
                                .monospace()
                                .size(11.5)
                                .color(Color32::from_rgb(120, 126, 138)),
                        );
                        ui.label(
                            RichText::new(&entry.message)
                                .monospace()
                                .size(11.5)
                                .color(color),
                        );
                    });
                }
            });
    }

    // ------------------------------------------------------------- windows

    fn settings_window(&mut self, ctx: &egui::Context, _snap: &UiState) {
        let mut open = self.show_settings;
        let mut save = false;
        let mut close = false;
        egui::Window::new("Настройки")
            .open(&mut open)
            .resizable(false)
            .collapsible(false)
            .show(ctx, |ui| {
                ui.set_min_width(520.0);
                let draft = &mut self.settings_draft;
                ui.checkbox(
                    &mut draft.quick_search,
                    "Быстрый поиск (остановиться на первой рабочей стратегии)",
                );
                ui.checkbox(
                    &mut draft.watchdog_enabled,
                    "Watchdog: следить за обходом и автоматически восстанавливать",
                );
                ui.checkbox(
                    &mut draft.extra_services,
                    "Расширенные пробы: Telegram, WhatsApp, Instagram",
                );
                ui.add_space(6.0);
                ui.separator();
                ui.add_space(4.0);
                ui.checkbox(
                    &mut draft.autostart,
                    "Автозапуск при входе в Windows (Планировщик заданий, без UAC)",
                );
                ui.checkbox(
                    &mut draft.force_tcp,
                    "Force TCP: запретить QUIC (UDP 443) в браузерах (QuicAllowed=0)",
                );
                ui.checkbox(
                    &mut draft.auto_update,
                    "Автообновление zapret с GitHub при проверке обновлений",
                );
                ui.checkbox(
                    &mut draft.auto_rollback,
                    "Автооткат zapret, если после обновления нет рабочих стратегий",
                );
                ui.add_space(6.0);
                ui.separator();
                ui.add_space(4.0);
                egui::Grid::new("settings_grid")
                    .num_columns(2)
                    .spacing([12.0, 8.0])
                    .show(ui, |ui| {
                        ui.label("Интервал watchdog");
                        ui.add(
                            egui::DragValue::new(&mut draft.check_interval)
                                .range(10..=120)
                                .suffix(" сек"),
                        );
                        ui.end_row();
                        ui.label("Порог сбоев подряд");
                        ui.add(egui::DragValue::new(&mut draft.fail_threshold).range(1..=5));
                        ui.end_row();
                        ui.label("Пауза после запуска winws");
                        ui.add(
                            egui::DragValue::new(&mut draft.bench_wait)
                                .range(1.0..=10.0)
                                .speed(0.1)
                                .suffix(" сек"),
                        );
                        ui.end_row();
                        ui.label("Таймаут проверок");
                        ui.add(
                            egui::DragValue::new(&mut draft.request_timeout)
                                .range(2.0..=10.0)
                                .speed(0.1)
                                .suffix(" сек"),
                        );
                        ui.end_row();
                        ui.label("Минимальный успех (0–1)");
                        ui.add(
                            egui::DragValue::new(&mut draft.min_success_rate)
                                .range(0.0..=1.0)
                                .speed(0.01),
                        );
                        ui.end_row();
                        ui.label("Хранить логи, дней");
                        ui.add(
                            egui::DragValue::new(&mut draft.log_keep_days)
                                .range(1..=365)
                                .suffix(" дн."),
                        );
                        ui.end_row();
                    });
                ui.add_space(6.0);
                ui.horizontal(|ui| {
                    ui.label("Уровень записи в файл журнала:");
                    for level in ["DEBUG", "INFO", "WARN", "ERROR"] {
                        if ui
                            .selectable_label(draft.log_level == level, level)
                            .clicked()
                        {
                            draft.log_level = level.to_string();
                        }
                    }
                });
                ui.add_space(6.0);
                ui.label("Режим YouTube WS (записывается в utils\\youtube_ws.enabled):");
                ui.horizontal_wrapped(|ui| {
                    for (value, label) in [
                        ("auto", "Авто (по zapret)"),
                        ("ws-disorder", "ws-disorder"),
                        ("ws-fake", "ws-fake"),
                        ("ws-disorder2", "ws-disorder2"),
                        ("disabled", "выключен"),
                    ] {
                        if ui
                            .selectable_label(draft.youtube_ws == value, label)
                            .clicked()
                        {
                            draft.youtube_ws = value.to_string();
                        }
                    }
                });
                ui.label(
                    RichText::new(
                        "«Авто (по zapret)» работает как service.bat: при отсутствии файла \
используется ws-disorder.",
                    )
                    .weak()
                    .size(11.0),
                );
                ui.add_space(10.0);
                ui.horizontal(|ui| {
                    if ui.button(RichText::new("Сохранить").strong()).clicked() {
                        save = true;
                    }
                    if ui.button("Закрыть без сохранения").clicked() {
                        close = true;
                    }
                });
                ui.label(
                    RichText::new(
                        "Автозапуск и Force TCP применяются сразу; списки и YouTube WS — при сохранении.",
                    )
                    .weak()
                    .size(11.0),
                );
            });
        if save {
            self.settings_draft.clamp();
            let _ = self.tx.send(Cmd::UpdateSettings(self.settings_draft.clone()));
            self.show_settings = false;
        } else if close || !open {
            self.show_settings = false;
        } else {
            self.show_settings = true;
        }
    }

    fn sites_window(&mut self, ctx: &egui::Context, _snap: &UiState) {
        let mut open = self.show_sites;
        let mut close = false;
        let tx = self.tx.clone();
        egui::Window::new("Мои адреса")
            .open(&mut open)
            .resizable(false)
            .collapsible(false)
            .show(ctx, |ui| {
                ui.set_min_width(560.0);
                ui.label(
                    RichText::new("Свои сайты — идут через обход zapret (list-general-user.txt):")
                        .strong(),
                );
                ui.horizontal(|ui| {
                    ui.add(
                        egui::TextEdit::singleline(&mut self.site_input)
                            .hint_text("example.com или https://example.com/page")
                            .desired_width(360.0),
                    );
                    if ui.button("Добавить").clicked() {
                        if let Some(domain) = normalize_site(&self.site_input) {
                            if !self.sites_draft.custom_sites.contains(&domain) {
                                self.sites_draft.custom_sites.push(domain.clone());
                            }
                            self.sites_draft
                                .excluded_sites
                                .retain(|x| x != &domain);
                            self.site_input.clear();
                            self.sites_msg = None;
                        } else {
                            self.sites_msg =
                                Some("Некорректный домен. Пример: example.com".to_string());
                        }
                    }
                });
                egui::ScrollArea::vertical()
                    .id_salt("custom_sites_scroll")
                    .max_height(120.0)
                    .show(ui, |ui| {
                        if self.sites_draft.custom_sites.is_empty() {
                            ui.label(RichText::new("пока пусто").weak());
                        }
                        let mut remove_idx: Option<usize> = None;
                        for (i, site) in self.sites_draft.custom_sites.iter().enumerate() {
                            ui.horizontal(|ui| {
                                ui.label(RichText::new(site).monospace());
                                if ui.small_button("Удалить").clicked() {
                                    remove_idx = Some(i);
                                }
                            });
                        }
                        if let Some(i) = remove_idx {
                            self.sites_draft.custom_sites.remove(i);
                        }
                    });

                ui.add_space(10.0);
                ui.label(
                    RichText::new(
                        "Исключения — НЕ идут через zapret (list-exclude-user.txt). YouTube и Discord исключить нельзя:",
                    )
                    .strong(),
                );
                ui.horizontal(|ui| {
                    ui.add(
                        egui::TextEdit::singleline(&mut self.exclude_input)
                            .hint_text("example.org")
                            .desired_width(360.0),
                    );
                    if ui.button("Добавить").clicked() {
                        if let Some(domain) = normalize_site(&self.exclude_input) {
                            if is_core_service_domain(&domain) {
                                self.sites_msg = Some(
                                    "Нельзя исключать из обхода YouTube и Discord — они всегда должны работать.".to_string(),
                                );
                            } else {
                                if !self.sites_draft.excluded_sites.contains(&domain) {
                                    self.sites_draft.excluded_sites.push(domain.clone());
                                }
                                self.sites_draft.custom_sites.retain(|x| x != &domain);
                                self.exclude_input.clear();
                                self.sites_msg = None;
                            }
                        } else {
                            self.sites_msg =
                                Some("Некорректный домен. Пример: example.org".to_string());
                        }
                    }
                });
                egui::ScrollArea::vertical()
                    .id_salt("excluded_sites_scroll")
                    .max_height(110.0)
                    .show(ui, |ui| {
                        if self.sites_draft.excluded_sites.is_empty() {
                            ui.label(RichText::new("пока пусто").weak());
                        }
                        let mut remove_idx: Option<usize> = None;
                        for (i, site) in self.sites_draft.excluded_sites.iter().enumerate() {
                            ui.horizontal(|ui| {
                                ui.label(RichText::new(site).monospace());
                                if ui.small_button("Удалить").clicked() {
                                    remove_idx = Some(i);
                                }
                            });
                        }
                        if let Some(i) = remove_idx {
                            self.sites_draft.excluded_sites.remove(i);
                        }
                    });

                ui.add_space(10.0);
                ui.separator();
                ui.checkbox(
                    &mut self.sites_draft.rutracker,
                    "RuTracker: добавить rutracker.net и rutracker.org в list-general-user.txt (обход DPI)",
                );
                ui.add_space(8.0);
                if let Some(msg) = &self.sites_msg {
                    ui.label(
                        RichText::new(msg)
                            .color(Color32::from_rgb(40, 110, 200))
                            .strong(),
                    );
                }
                ui.horizontal(|ui| {
                    if ui
                        .add_enabled(
                            !_snap.busy,
                            egui::Button::new(RichText::new("Применить").strong()),
                        )
                        .clicked()
                    {
                        self.sites_draft.clamp();
                        let _ = tx.send(Cmd::UpdateSettings(self.sites_draft.clone()));
                        self.sites_msg = Some(
                            "Сохранено — списки zapret обновлены (подробности в журнале)."
                                .to_string(),
                        );
                    }
                    if ui.button("Закрыть").clicked() {
                        close = true;
                    }
                });
                ui.label(
                    RichText::new(
                        "Изменения списков применятся к следующему запуску winws (кнопка «Подобрать стратегию», «Переподключить» или перезапуск).",
                    )
                    .weak()
                    .size(11.0),
                );
            });
        if close {
            open = false;
        }
        self.show_sites = open;
    }

    fn updates_window(&mut self, ctx: &egui::Context, snap: &UiState) {
        let mut open = self.show_updates;
        let tx = self.tx.clone();
        egui::Window::new("Обновления")
            .open(&mut open)
            .resizable(false)
            .collapsible(false)
            .show(ctx, |ui| {
                ui.set_min_width(560.0);
                ui.label(format!("Rust-менеджер: v{}", paths::APP_VERSION));
                ui.label(format!(
                    "zapret: {}",
                    if snap.zapret_version.is_empty() {
                        "версия неизвестна"
                    } else {
                        snap.zapret_version.as_str()
                    }
                ));
                if let Some(root) = &snap.root {
                    ui.label(
                        RichText::new(root.display().to_string())
                            .weak()
                            .size(11.0),
                    );
                }
                ui.add_space(6.0);
                if ui
                    .add_enabled(
                        !snap.busy,
                        egui::Button::new(RichText::new("Проверить обновления").strong()),
                    )
                    .clicked()
                {
                    let _ = tx.send(Cmd::CheckUpdates);
                }
                if let Some(info) = &snap.update_info {
                    ui.add_space(6.0);
                    ui.separator();
                    if info.zapret_newer {
                        ui.label(
                            RichText::new(format!(
                                "Доступно обновление zapret: {} → {}",
                                if snap.zapret_version.is_empty() {
                                    "—"
                                } else {
                                    snap.zapret_version.as_str()
                                },
                                info.zapret_tag
                            ))
                            .strong()
                            .color(Color32::from_rgb(40, 150, 80)),
                        );
                        if ui
                            .add_enabled(
                                !snap.busy,
                                egui::Button::new(format!(
                                    "Обновить zapret до {} (с бэкапом и автооткатом)",
                                    info.zapret_tag
                                )),
                            )
                            .clicked()
                        {
                            let _ = tx.send(Cmd::InstallZapretUpdate);
                        }
                    } else if !info.zapret_error.is_empty() {
                        ui.label(
                            RichText::new(format!("zapret: {}", info.zapret_error))
                                .color(Color32::from_rgb(200, 130, 20)),
                        );
                    } else if !info.zapret_tag.is_empty() {
                        ui.label(format!(
                            "zapret: установлена последняя версия (на GitHub {})",
                            info.zapret_tag
                        ));
                    }

                    if info.manager_newer {
                        ui.label(
                            RichText::new(format!(
                                "Доступно обновление менеджера: {} → {}",
                                paths::APP_VERSION,
                                info.manager_tag
                            ))
                            .strong()
                            .color(Color32::from_rgb(40, 150, 80)),
                        );
                        if ui
                            .add_enabled(
                                !snap.busy,
                                egui::Button::new(format!(
                                    "Обновить менеджер до {}",
                                    info.manager_tag
                                )),
                            )
                            .clicked()
                        {
                            let _ = tx.send(Cmd::InstallManagerUpdate);
                        }
                    } else if !info.manager_error.is_empty() {
                        ui.label(
                            RichText::new(format!("Менеджер: {}", info.manager_error))
                                .weak()
                                .size(11.5),
                        );
                    } else if !info.manager_tag.is_empty() {
                        ui.label(format!(
                            "Менеджер: обновлений нет (на GitHub {})",
                            info.manager_tag
                        ));
                    }
                }
                ui.add_space(8.0);
                ui.separator();
                ui.label(RichText::new("Резервные копии zapret (откат):").strong());
                if snap.backups.is_empty() {
                    ui.label(RichText::new("резервных копий пока нет").weak());
                } else {
                    egui::ScrollArea::vertical()
                        .id_salt("backups_scroll")
                        .max_height(150.0)
                        .show(ui, |ui| {
                            for backup in &snap.backups {
                                ui.horizontal(|ui| {
                                    let name = Path::new(backup)
                                        .file_name()
                                        .map(|n| n.to_string_lossy().to_string())
                                        .unwrap_or_else(|| backup.clone());
                                    ui.label(RichText::new(&name).monospace().size(11.5));
                                    if ui
                                        .add_enabled(!snap.busy, egui::Button::new("Откатить"))
                                        .clicked()
                                    {
                                        let _ = tx.send(Cmd::RestoreBackup(backup.clone()));
                                    }
                                });
                            }
                        });
                }
                ui.add_space(6.0);
                ui.label(
                    RichText::new(
                        "Автопроверка и автоустановка обновлений zapret включаются в Настройках (Автообновление). \
Самообновление менеджера заработает после публикации релизов Rust-версии на GitHub.",
                    )
                    .weak()
                    .size(11.0),
                );
            });
        self.show_updates = open;
    }

    fn tools_window(&mut self, ctx: &egui::Context, snap: &UiState) {
        let mut open = self.show_tools;
        let tx = self.tx.clone();
        egui::Window::new("Discord и BCU")
            .open(&mut open)
            .resizable(false)
            .collapsible(false)
            .show(ctx, |ui| {
                ui.set_min_width(500.0);
                ui.label(RichText::new("Discord").strong());
                let discord_installed = snap.discord_exe.is_some();
                if discord_installed {
                    ui.label(format!(
                        "Установлен{}.",
                        if snap.discord_version.is_empty() {
                            String::new()
                        } else {
                            format!(" (версия {})", snap.discord_version)
                        }
                    ));
                    if ui
                        .button(RichText::new("Открыть Discord").strong())
                        .clicked()
                    {
                        let _ = tx.send(Cmd::LaunchDiscord);
                    }
                } else {
                    ui.label(RichText::new("Не найден.").weak());
                    if ui
                        .add_enabled(
                            !snap.busy,
                            egui::Button::new(RichText::new("Установить Discord").strong()),
                        )
                        .clicked()
                    {
                        let _ = tx.send(Cmd::InstallDiscord);
                    }
                    ui.label(
                        RichText::new(
                            "Скачивается официальный установщик с discord.com и запускается тихая установка.",
                        )
                        .weak()
                        .size(11.0),
                    );
                }
                ui.add_space(8.0);
                ui.separator();
                ui.add_space(4.0);
                ui.label(RichText::new("BCU — Bulk Crap Uninstaller").strong());
                let bcu_installed = snap.bcu_exe.is_some();
                if bcu_installed {
                    ui.label(format!(
                        "Установлен{}.",
                        if snap.bcu_version.is_empty() {
                            String::new()
                        } else {
                            format!(" (версия {})", snap.bcu_version)
                        }
                    ));
                    if let Some(exe) = &snap.bcu_exe {
                        ui.label(RichText::new(exe).weak().size(11.0));
                    }
                    ui.horizontal_wrapped(|ui| {
                        if ui
                            .button(RichText::new("Открыть BCU").strong())
                            .clicked()
                        {
                            let _ = tx.send(Cmd::LaunchBcu);
                        }
                        if ui
                            .add_enabled(!snap.busy, egui::Button::new("Обновить BCU"))
                            .clicked()
                        {
                            let _ = tx.send(Cmd::InstallBcu);
                        }
                        if ui
                            .add_enabled(!snap.busy, egui::Button::new("Удалить BCU"))
                            .clicked()
                        {
                            let _ = tx.send(Cmd::RemoveBcu);
                        }
                    });
                } else {
                    ui.label(RichText::new("Не установлен.").weak());
                    if ui
                        .add_enabled(
                            !snap.busy,
                            egui::Button::new(RichText::new("Установить BCU").strong()),
                        )
                        .clicked()
                    {
                        let _ = tx.send(Cmd::InstallBcu);
                    }
                    ui.label(
                        RichText::new(
                            "Портативная версия скачивается с GitHub (BCUninstaller/Bulk-Crap-Uninstaller) в %LOCALAPPDATA%\\ZapretManagerRS\\tools. Прогресс — в верхней панели, отмена — «Отменить операцию».",
                        )
                        .weak()
                        .size(11.0),
                    );
                }
            });
        self.show_tools = open;
    }

    // ------------------------------------------------------ переводчик YouTube

    /// Переключает полноэкранный режим плеера (borderless fullscreen окна приложения).
    fn set_fullscreen(&mut self, ctx: &egui::Context, on: bool) {
        if self.player_fullscreen == on {
            return;
        }
        self.player_fullscreen = on;
        ctx.send_viewport_cmd(egui::ViewportCommand::Fullscreen(on));
        ctx.request_repaint();
    }

    fn translator_window(&mut self, ctx: &egui::Context, snap: &UiState) {
        // Подхватываем новый результат перевода в плеер.
        if let Some(res) = &snap.translate_result {
            if self.player_loaded.as_deref() != Some(res.video.as_str()) {
                if self.player.is_none() && self.player_init_error.is_none() {
                    match Player::new(translator::ffmpeg_path(), translator::ffprobe_path()) {
                        Ok(p) => self.player = Some(p),
                        Err(e) => {
                            self.player_init_error = Some(format!("Плеер недоступен: {}", e))
                        }
                    }
                }
                if let Some(p) = self.player.as_mut() {
                    match p.load(ctx, Path::new(&res.video), true) {
                        Ok(()) => {
                            self.player_loaded = Some(res.video.clone());
                            self.player_init_error = None;
                        }
                        Err(e) => {
                            self.player_loaded = Some(res.video.clone());
                            self.player_init_error =
                                Some(format!("Не удалось открыть видео: {}", e));
                        }
                    }
                }
            }
        } else if self.player_loaded.is_some() {
            if let Some(p) = self.player.as_mut() {
                p.stop();
            }
            self.player_loaded = None;
        }

        let mut open = self.show_translator;
        let tx = self.tx.clone();
        let state_for_cancel = self.state.clone();
        let mut enter_fullscreen = false;
        egui::Window::new("Переводчик YouTube")
            .open(&mut open)
            .resizable(true)
            .default_size([1000.0, 780.0])
            .default_pos([70.0, 30.0])
            .collapsible(false)
            .show(ctx, |ui| {
                ui.set_min_width(900.0);
                let mut start_translate = false;
                ui.horizontal(|ui| {
                    ui.label(RichText::new("Ссылка на видео:").strong());
                    let url_resp = ui.add(
                        egui::TextEdit::singleline(&mut self.tr_url)
                            .hint_text("https://www.youtube.com/watch?v=... (можно без https://)")
                            .desired_width(430.0),
                    );
                    if url_resp.has_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) {
                        start_translate = true;
                    }
                    if ui
                        .button("Вставить")
                        .on_hover_text("Вставить ссылку из буфера обмена (Ctrl+V)")
                        .clicked()
                    {
                        url_resp.request_focus();
                        ui.ctx()
                            .send_viewport_cmd(egui::ViewportCommand::RequestPaste);
                    }
                    if ui
                        .add_enabled(
                            !snap.busy && !self.tr_url.trim().is_empty(),
                            egui::Button::new(RichText::new("Перевести").strong()),
                        )
                        .clicked()
                    {
                        start_translate = true;
                    }
                });
                let start_translate_now = start_translate && !snap.busy && !self.tr_url.trim().is_empty();
                ui.horizontal_wrapped(|ui| {
                    ui.add_enabled_ui(!snap.busy, |ui| {
                        ui.label("Движок:");
                        ui.selectable_value(
                            &mut self.tr_engine,
                            "yandex".to_string(),
                            "Яндекс (быстро, нейроголос)",
                        )
                        .on_hover_text(
                            "Перевод и нейроозвучка как в Яндекс Браузере: качественный перевод, живые голоса, оригинальная речь не слышна",
                        );
                        ui.selectable_value(
                            &mut self.tr_engine,
                            "whisper".to_string(),
                            "Whisper + Google (запасной)",
                        )
                        .on_hover_text(
                            "Распознавание Whisper на этом ПК, перевод Google Translate и озвучка edge-tts / Google TTS. Дольше и требует скачивания модели Whisper",
                        );
                        ui.separator();
                        ui.checkbox(
                            &mut self.tr_dub,
                            "Файл-дубляж (отдельный MP4 с русской дорожкой)",
                        );
                    });
                });
                let whisper = self.tr_engine == "whisper";
                if whisper {
                    ui.horizontal_wrapped(|ui| {
                        ui.add_enabled_ui(!snap.busy, |ui| {
                            ui.label("Модель Whisper:");
                            ui.selectable_value(
                                &mut self.tr_model,
                                "turbo".to_string(),
                                "turbo (качество)",
                            );
                            ui.selectable_value(
                                &mut self.tr_model,
                                "small".to_string(),
                                "small (быстрее)",
                            );
                            ui.separator();
                            ui.label("Голос:");
                            for (voice, label) in crate::tts::VOICES {
                                ui.selectable_value(
                                    &mut self.tr_voice,
                                    voice.to_string(),
                                    label,
                                );
                            }
                        });
                    });
                }
                let hint = if whisper {
                    "Результат: MP4 с двумя дорожками (Оригинал + Русский перевод) и субтитры .srt. \
Голос — нейросетевой Microsoft (edge-tts), перевод — Google Translate; русский язык видео определяется автоматически. \
При первом запуске скачиваются yt-dlp, ffmpeg, whisper.cpp (~21 МБ) и модель Whisper (548/466 МБ)."
                } else {
                    "Результат: MP4 с двумя дорожками (Оригинал + нейроозвучка Яндекса, без примеси оригинальной речи) и субтитры .srt, если Яндекс их отдал. \
Движок Яндекс (как в Яндекс Браузере) переводит и озвучивает на своих серверах; при первом запуске скачиваются только yt-dlp и ffmpeg. \
Если Яндекс недоступен, автоматически включится запасной вариант Whisper + Google."
                };
                ui.label(RichText::new(hint).weak().size(11.0));
                if start_translate_now {
                    let options = TranslateOptions {
                        engine: self.tr_engine.clone(),
                        model: self.tr_model.clone(),
                        voice: self.tr_voice.clone(),
                        dub_file: self.tr_dub,
                    };
                    let _ = tx.send(Cmd::Translate {
                        url: self.tr_url.trim().to_string(),
                        options,
                    });
                }
                if snap.busy {
                    if let Some(tp) = &snap.translate_progress {
                        ui.add_space(4.0);
                        let frac = tp.fraction.unwrap_or(0.0);
                        ui.horizontal(|ui| {
                            ui.add(
                                egui::ProgressBar::new(frac)
                                    .animate(tp.fraction.is_none())
                                    .text(format!("{} — {}", tp.stage, tp.detail)),
                            );
                            if ui.button("Отменить перевод").clicked() {
                                if let Ok(mut st) = state_for_cancel.lock() {
                                    st.cancel_requested = true;
                                }
                            }
                        });
                    }
                }
                if let Some(res) = &snap.translate_result {
                    ui.add_space(4.0);
                    ui.horizontal_wrapped(|ui| {
                        ui.label(RichText::new("Файл:").strong());
                        ui.label(RichText::new(&res.video).monospace().size(11.5));
                        if ui.button("Открыть папку").clicked() && !res.dir.is_empty() {
                            paths::open_folder(Path::new(&res.dir));
                        }
                        if res.dub.is_some() {
                            ui.label(
                                RichText::new("(+ файл-дубляж video.dub.mp4)")
                                    .weak()
                                    .size(11.0),
                            );
                        }
                    });
                }
                ui.add_space(4.0);
                ui.separator();
                if let Some(err) = &self.player_init_error {
                    ui.colored_label(Color32::from_rgb(215, 70, 70), err);
                }
                if let Some(player) = self.player.as_mut() {
                    player.update();
                    if player.ui(ui) {
                        enter_fullscreen = true;
                    }
                } else {
                    ui.add_space(8.0);
                    ui.label(
                        RichText::new(
                            "Видео появится здесь после перевода. Вставьте ссылку на YouTube и нажмите «Перевести».",
                        )
                        .weak(),
                    );
                }
            });
        if enter_fullscreen {
            self.set_fullscreen(ctx, true);
        }
        if !open {
            if let Some(p) = self.player.as_mut() {
                p.pause();
            }
            if self.player_fullscreen {
                self.set_fullscreen(ctx, false);
            }
        }
        self.show_translator = open;
    }
}

impl eframe::App for ManagerApp {
    fn logic(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        if self.tray_signals.show.swap(false, Ordering::SeqCst) {
            ctx.send_viewport_cmd(egui::ViewportCommand::Visible(true));
            ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(false));
            ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
            self.hidden_to_tray = false;
            ctx.request_repaint();
        }
        if self.tray_signals.quit.swap(false, Ordering::SeqCst) {
            self.quitting = true;
            let _ = self.quit.load(Ordering::SeqCst);
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            return;
        }
        let exit_requested = self
            .state
            .lock()
            .map(|st| st.exit_requested)
            .unwrap_or(false);
        if exit_requested && !self.quitting {
            self.quitting = true;
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
        }
    }

    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        let active_player =
            (self.show_translator && self.player.is_some()) || self.player_fullscreen;
        ctx.request_repaint_after(Duration::from_millis(if active_player { 16 } else { 200 }));
        if ctx.input(|i| i.viewport().close_requested()) && !self.quitting {
            // Закрытие крестиком — прячем окно в трей (обход продолжает работать).
            ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
            if self.player_fullscreen {
                self.set_fullscreen(&ctx, false);
            }
            ctx.send_viewport_cmd(egui::ViewportCommand::Visible(false));
            self.hidden_to_tray = true;
            return;
        }
        let snap = match self.state.lock() {
            Ok(state) => state.clone(),
            Err(_) => return,
        };

        let fs_key = ctx.input(|i| i.key_pressed(egui::Key::F11));
        if self.player_fullscreen {
            // Полноэкранный плеер: вместо основного интерфейса — только видео и управление.
            if ctx.input(|i| i.key_pressed(egui::Key::Escape)) || fs_key {
                self.set_fullscreen(&ctx, false);
                return;
            }
            let mut exit = !self.show_translator;
            if !exit {
                if let Some(player) = self.player.as_mut() {
                    player.update();
                    if player.fullscreen_ui(ui) {
                        exit = true;
                    }
                } else {
                    exit = true;
                }
            }
            if exit {
                self.set_fullscreen(&ctx, false);
            }
            return;
        }

        egui::Panel::top("top").show(ui, |ui| self.top_ui(ui, &snap));
        egui::Panel::bottom("log_panel")
            .resizable(true)
            .default_size(190.0)
            .min_size(90.0)
            .show(ui, |ui| self.log_ui(ui, &snap));
        egui::Panel::left("side")
            .resizable(false)
            .exact_size(260.0)
            .show(ui, |ui| self.side_ui(ui, &snap));
        egui::CentralPanel::default().show(ui, |ui| self.central_ui(ui, &snap));

        if self.show_settings {
            self.settings_window(&ctx, &snap);
        }
        if self.show_sites {
            self.sites_window(&ctx, &snap);
        }
        if self.show_updates {
            self.updates_window(&ctx, &snap);
        }
        if self.show_tools {
            self.tools_window(&ctx, &snap);
        }
        if self.show_translator {
            self.translator_window(&ctx, &snap);
        }
        // F11 — войти в полноэкранный просмотр, если открыт переводчик с видео.
        if fs_key
            && self.show_translator
            && self.player.as_ref().map(|p| p.has_video()).unwrap_or(false)
        {
            self.set_fullscreen(&ctx, true);
        }
    }
}

fn status_style(status: RunStatus) -> (&'static str, Color32) {
    match status {
        RunStatus::Active => ("Обход активен", Color32::from_rgb(40, 160, 85)),
        RunStatus::Testing | RunStatus::Starting => {
            ("Проверка стратегий…", Color32::from_rgb(40, 110, 200))
        }
        RunStatus::Reconnecting => ("Переподключение…", Color32::from_rgb(200, 140, 20)),
        RunStatus::NoInternet => ("Нет интернета", Color32::from_rgb(220, 130, 30)),
        RunStatus::Error => ("Ошибка", Color32::from_rgb(215, 70, 70)),
        RunStatus::Stopped => ("Остановлено", Color32::from_rgb(130, 136, 148)),
        RunStatus::Idle => ("Готово к запуску", Color32::from_rgb(130, 136, 148)),
    }
}

fn short_time(iso: &str) -> String {
    if let Some((_, time)) = iso.split_once('T') {
        time.chars().take(8).collect()
    } else if !iso.is_empty() {
        iso.chars().take(10).collect()
    } else {
        "—".to_string()
    }
}

fn install_fonts(ctx: &egui::Context) {
    let mut fonts = egui::FontDefinitions::default();
    if let Ok(data) = std::fs::read(r"C:\Windows\Fonts\segoeui.ttf") {
        fonts.font_data.insert(
            "segoe_ui".to_string(),
            Arc::new(egui::FontData::from_owned(data)),
        );
        fonts
            .families
            .entry(egui::FontFamily::Proportional)
            .or_default()
            .insert(0, "segoe_ui".to_string());
    }
    if let Ok(data) = std::fs::read(r"C:\Windows\Fonts\consola.ttf") {
        fonts.font_data.insert(
            "consolas".to_string(),
            Arc::new(egui::FontData::from_owned(data)),
        );
        fonts
            .families
            .entry(egui::FontFamily::Monospace)
            .or_default()
            .insert(0, "consolas".to_string());
    }
    ctx.set_fonts(fonts);
}

// --------------------------------------------------------------------- icon

fn ico_to_rgba(data: &[u8], want: u32) -> Option<(Vec<u8>, u32, u32)> {
    if data.len() < 6 {
        return None;
    }
    let count = u16::from_le_bytes([data[4], data[5]]) as usize;
    let mut best: Option<(u32, usize, usize)> = None;
    for i in 0..count {
        let off = 6 + i * 16;
        if off + 16 > data.len() {
            break;
        }
        let w = data[off] as u32;
        let w = if w == 0 { 256 } else { w };
        let size = u32::from_le_bytes([data[off + 8], data[off + 9], data[off + 10], data[off + 11]])
            as usize;
        let img_off = u32::from_le_bytes([
            data[off + 12],
            data[off + 13],
            data[off + 14],
            data[off + 15],
        ]) as usize;
        if img_off + size > data.len() || size < 40 {
            continue;
        }
        let bpp = u16::from_le_bytes([data[off + 6], data[off + 7]]);
        if bpp != 32 {
            continue;
        }
        if &data[img_off..img_off + 4] == b"PK\x03\x04" {
            continue; // PNG-сжатые кадры не используем
        }
        let better = match best {
            None => true,
            Some((bw, _, _)) => {
                (w == want && bw != want) || (bw != want && w > bw && w <= want) || (bw > want && w < bw && w >= want) || (bw < want && w > bw)
            }
        };
        if better {
            best = Some((w, img_off, size));
        }
    }
    let (_want_size, img_off, _size) = best?;
    let header = &data[img_off..img_off + 40];
    let width = i32::from_le_bytes([header[4], header[5], header[6], header[7]]);
    let height = i32::from_le_bytes([header[8], header[9], header[10], header[11]]) / 2;
    let img_bpp = u16::from_le_bytes([header[14], header[15]]);
    if width <= 0 || height <= 0 || img_bpp != 32 {
        return None;
    }
    let w = width as u32;
    let h = height as u32;
    if h == 0 || w == 0 {
        return None;
    }
    let stride = (w * 4) as usize;
    let pixels = &data[img_off + 40..];
    if pixels.len() < stride * h as usize {
        return None;
    }
    let mut rgba = Vec::with_capacity((w * h * 4) as usize);
    for y in 0..h {
        let src_row = (h - 1 - y) as usize * stride;
        for x in 0..w {
            let p = src_row + x as usize * 4;
            rgba.push(pixels[p + 2]);
            rgba.push(pixels[p + 1]);
            rgba.push(pixels[p]);
            rgba.push(pixels[p + 3]);
        }
    }
    Some((rgba, w, h))
}

/// Иконка окна для ViewportBuilder::with_icon.
pub fn window_icon() -> Option<egui::IconData> {
    let data = include_bytes!("../assets/app.ico");
    let (rgba, width, height) = ico_to_rgba(data, 256)?;
    Some(egui::IconData {
        rgba,
        width,
        height,
    })
}

fn tray_icon_image() -> Option<tray_icon::Icon> {
    let data = include_bytes!("../assets/app.ico");
    let (rgba, width, height) = ico_to_rgba(data, 32)?;
    tray_icon::Icon::from_rgba(rgba, width, height).ok()
}

// --------------------------------------------------------------------- tray

fn build_tray(ctx: &egui::Context, signals: Arc<TraySignals>) -> Result<tray_icon::TrayIcon, String> {
    use tray_icon::menu::{Menu, MenuItem, PredefinedMenuItem};
    use tray_icon::TrayIconBuilder;

    let menu = Menu::new();
    let open_item = MenuItem::with_id("open", "Открыть Zapret Manager RS", true, None);
    let quit_item = MenuItem::with_id("quit", "Выход (остановить обход)", true, None);
    menu.append(&open_item).map_err(|e| e.to_string())?;
    menu.append(&PredefinedMenuItem::separator())
        .map_err(|e| e.to_string())?;
    menu.append(&quit_item).map_err(|e| e.to_string())?;

    let mut builder = TrayIconBuilder::new()
        .with_menu(Box::new(menu))
        .with_tooltip("Zapret Manager RS");
    if let Some(icon) = tray_icon_image() {
        builder = builder.with_icon(icon);
    }
    let tray = builder.build().map_err(|e| e.to_string())?;

    let ctx = ctx.clone();
    std::thread::Builder::new()
        .name("zm-tray".to_string())
        .spawn(move || {
            use tray_icon::{MouseButton, MouseButtonState, TrayIconEvent};
            let menu_rx = tray_icon::menu::MenuEvent::receiver();
            let tray_rx = tray_icon::TrayIconEvent::receiver();
            loop {
                let mut changed = false;
                while let Ok(event) = menu_rx.try_recv() {
                    match event.id.as_ref() {
                        "open" => {
                            signals.show.store(true, Ordering::SeqCst);
                            changed = true;
                        }
                        "quit" => {
                            signals.quit.store(true, Ordering::SeqCst);
                            changed = true;
                        }
                        _ => {}
                    }
                }
                while let Ok(event) = tray_rx.try_recv() {
                    match event {
                        TrayIconEvent::Click {
                            button: MouseButton::Left,
                            button_state: MouseButtonState::Up,
                            ..
                        }
                        | TrayIconEvent::DoubleClick { .. } => {
                            signals.show.store(true, Ordering::SeqCst);
                            changed = true;
                        }
                        _ => {}
                    }
                }
                if changed {
                    ctx.request_repaint();
                }
                std::thread::sleep(Duration::from_millis(120));
            }
        })
        .ok();
    Ok(tray)
}
