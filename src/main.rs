#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]
// main.rs — MASTER-K80S 절단 시간 측정기 (USR-W610)

use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant};

use chrono::Local;
use clap::Parser;
use eframe::egui;

use cutting_timer::config::{self, AppConfig};
use cutting_timer::csv_logger::{self, CsvLogger, CsvRow};
use cutting_timer::poller::{self, PollerEvent, PollerHandle};
use cutting_timer::protocol::{self, PlcSnapshot};
use cutting_timer::timer::{
    CuttingTimerEngine, TriggerConfig, TriggerEdge, TriggerOutcome,
};

const MAX_COMM_LOG_LINES: usize = 300;

// ── CLI ───────────────────────────────────────────────────────────────────────

#[derive(Parser)]
#[command(name = "cutting_timer")]
struct Cli {
    #[arg(long)]
    log_file: Option<String>,

    #[arg(long)]
    config_file: Option<String>,
}

// ── App state ─────────────────────────────────────────────────────────────────

struct App {
    // config persistence
    config_path: PathBuf,
    saved_config: AppConfig,

    // connection
    host: String,
    port_str: String,
    station_str: String,
    poll_ms_str: String,
    monitoring: bool,
    active_session: Arc<AtomicU64>,
    session_id: u64,
    poller_handle: Option<PollerHandle>,
    rx: Option<mpsc::Receiver<PollerEvent>>,

    // status
    status_text: String,
    status_color: egui::Color32,
    warn_repeat_cnt: u32,
    last_warn_msg: String,

    // PLC data
    snapshot: Option<PlcSnapshot>,
    d1_value: Option<u16>,

    // trigger config
    trigger_cfg: TriggerConfig,

    // timer (single source of truth for measurement state & recent history)
    engine: CuttingTimerEngine,

    // comm log
    comm_log: VecDeque<String>,

    // csv
    csv_logger: CsvLogger,
    last_csv_flush: Instant,

    // error dialog
    error_msg: Option<String>,
}

impl App {
    fn new(log_path: PathBuf, config_path: PathBuf) -> Self {
        let saved_config = AppConfig::load(&config_path);
        let mut csv_logger = CsvLogger::new(log_path.clone());
        let backup_notice = csv_logger.recover_backup();
        let initial_count = csv_logger::load_last_cut_count_with_backup(&log_path);

        let mut app = Self {
            config_path,
            host: saved_config.host.clone(),
            port_str: saved_config.port.to_string(),
            station_str: saved_config.station.to_string(),
            poll_ms_str: saved_config.poll_ms.to_string(),
            monitoring: false,
            active_session: Arc::new(AtomicU64::new(0)),
            session_id: 0,
            poller_handle: None,
            rx: None,
            status_text: "대기".to_string(),
            status_color: egui::Color32::from_rgb(0xCC, 0x00, 0x00),
            warn_repeat_cnt: 0,
            last_warn_msg: String::new(),
            snapshot: None,
            d1_value: None,
            trigger_cfg: saved_config.trigger.clone(),
            saved_config,
            engine: CuttingTimerEngine::new(initial_count),
            comm_log: VecDeque::with_capacity(MAX_COMM_LOG_LINES),
            csv_logger,
            last_csv_flush: Instant::now(),
            error_msg: None,
        };

        if let Some(msg) = backup_notice {
            app.push_log(&msg);
        }

        app
    }

    fn push_log(&mut self, msg: &str) {
        let now = Local::now();
        let line = format!("[{}] {}", now.format("%H:%M:%S"), msg);
        if self.comm_log.len() >= MAX_COMM_LOG_LINES {
            self.comm_log.pop_front();
        }
        self.comm_log.push_back(line);
    }

    fn persist_config(&mut self) {
        self.saved_config.trigger = self.trigger_cfg.clone();
        if let Ok(poll_cfg) = poller::validate_inputs(
            &self.host,
            &self.port_str,
            &self.station_str,
            &self.poll_ms_str,
        ) {
            self.saved_config.host = poll_cfg.host;
            self.saved_config.port = poll_cfg.port;
            self.saved_config.station = poll_cfg.station;
            self.saved_config.poll_ms = poll_cfg.poll_ms;
        }
        if let Err(err) = self.saved_config.save(&self.config_path) {
            self.push_log(&format!("설정 저장 실패: {}", err));
        }
    }

    fn start_monitoring(&mut self, ctx: &egui::Context) {
        let cfg = match poller::validate_inputs(
            &self.host,
            &self.port_str,
            &self.station_str,
            &self.poll_ms_str,
        ) {
            Ok(c) => c,
            Err(msg) => {
                self.error_msg = Some(msg);
                return;
            }
        };

        self.host = cfg.host.clone();
        self.port_str = cfg.port.to_string();
        self.station_str = cfg.station.to_string();
        self.poll_ms_str = cfg.poll_ms.to_string();
        self.persist_config();

        if let Some(h) = self.poller_handle.take() {
            h.stop();
        }
        self.session_id += 1;
        let sid = self.session_id;
        self.active_session.store(sid, Ordering::Relaxed);
        self.engine.clear_prev_bits();

        let (tx, rx) = mpsc::channel();
        let repaint_ctx = ctx.clone();
        let handle = PollerHandle::start(
            cfg,
            sid,
            Arc::clone(&self.active_session),
            tx,
            Some(Arc::new(move || repaint_ctx.request_repaint())),
        );

        self.poller_handle = Some(handle);
        self.rx = Some(rx);
        self.monitoring = true;
        self.status_text = "연결 중...".to_string();
        self.status_color = egui::Color32::from_rgb(0xE6, 0x7E, 0x22);
        self.warn_repeat_cnt = 0;
        self.last_warn_msg.clear();
        self.push_log("모니터링 시작");
    }

    fn stop_monitoring(&mut self) {
        self.session_id += 1;
        self.active_session.store(self.session_id, Ordering::Relaxed);
        if let Some(h) = self.poller_handle.take() {
            h.stop();
        }
        self.rx = None;
        if let Some(abort_msg) = self.engine.abort_auto_if_running("모니터링 중지") {
            self.push_log(&abort_msg);
        } else {
            self.engine.clear_prev_bits();
        }
        self.monitoring = false;
        self.status_text = "연결 안 됨".to_string();
        self.status_color = egui::Color32::from_rgb(0xCC, 0x00, 0x00);
        self.push_log("모니터링 중지");
    }

    fn record_cut(&mut self, rec: cutting_timer::timer::CutRecord, log_msg: &str) {
        self.push_log(log_msg);
        let row = CsvRow {
            count: rec.count,
            start_wall: rec.start_wall,
            end_wall: rec.end_wall,
            elapsed_secs: rec.elapsed_secs,
        };
        if let Some(csv_msg) = self.csv_logger.enqueue_and_flush(row) {
            self.push_log(&csv_msg);
        }
    }

    fn drain_events(&mut self) {
        let mut events = Vec::new();
        if let Some(rx) = &self.rx {
            while let Ok(ev) = rx.try_recv() {
                events.push(ev);
            }
        }
        for ev in events {
            if ev.session_id() != self.session_id {
                continue;
            }
            match ev {
                PollerEvent::Connected { detail, .. } => {
                    self.engine.clear_prev_bits();
                    self.status_text = "모니터링 중".to_string();
                    self.status_color = egui::Color32::from_rgb(0x27, 0xAE, 0x60);
                    self.warn_repeat_cnt = 0;
                    self.last_warn_msg.clear();
                    self.push_log(&format!("연결 성공 ({})", detail));
                }
                PollerEvent::Data { snapshot, .. } => {
                    if self.warn_repeat_cnt > 0 {
                        self.push_log("PLC 통신 정상 복구됨");
                        self.warn_repeat_cnt = 0;
                        self.last_warn_msg.clear();
                        self.status_text = "모니터링 중".to_string();
                        self.status_color = egui::Color32::from_rgb(0x27, 0xAE, 0x60);
                    } else if self.monitoring {
                        self.status_text = "모니터링 중".to_string();
                        self.status_color = egui::Color32::from_rgb(0x27, 0xAE, 0x60);
                    }
                    self.snapshot = Some(snapshot);
                    self.d1_value = Some(snapshot.d1);
                    let bits = snapshot.to_bit_map();
                    let outcome = self.engine.process_bits(bits, &self.trigger_cfg);
                    match outcome {
                        TriggerOutcome::Started(msg) => {
                            self.push_log(&msg);
                        }
                        TriggerOutcome::Stopped(rec, msg) => {
                            self.record_cut(rec, &msg);
                        }
                        TriggerOutcome::Aborted(msg) => {
                            self.push_log(&msg);
                        }
                        TriggerOutcome::None => {}
                    }
                }
                PollerEvent::Warn { message, .. } => {
                    if message == self.last_warn_msg {
                        self.warn_repeat_cnt += 1;
                        self.status_text = format!("응답 지연 ({})", self.warn_repeat_cnt);
                    } else {
                        self.warn_repeat_cnt = 1;
                        self.last_warn_msg = message.clone();
                        self.status_text = "통신 주의".to_string();
                        self.push_log(&format!("주의: {}", message));
                    }
                    self.status_color = egui::Color32::from_rgb(0xE6, 0x7E, 0x22);
                }
                PollerEvent::Reconnecting { message, .. } => {
                    if let Some(abort_msg) = self.engine.abort_auto_if_running("통신 끊김") {
                        self.push_log(&abort_msg);
                    } else {
                        self.engine.clear_prev_bits();
                    }
                    self.status_text = "재연결 대기...".to_string();
                    self.status_color = egui::Color32::from_rgb(0xE6, 0x7E, 0x22);
                    if message != self.last_warn_msg {
                        self.push_log(&message);
                        self.last_warn_msg = message;
                        self.warn_repeat_cnt = 1;
                    }
                }
            }
        }
    }

    fn flush_csv(&mut self) {
        if self.last_csv_flush.elapsed() >= Duration::from_secs(5) {
            self.last_csv_flush = Instant::now();
            if let Some(m) = self.csv_logger.flush() {
                self.push_log(&m);
            }
        }
    }

    fn manual_start(&mut self) {
        if let Some(msg) = self.engine.start_manual() {
            self.push_log(&msg);
        }
    }

    fn manual_end(&mut self) {
        if let Some((rec, msg)) = self.engine.stop_manual() {
            self.record_cut(rec, &msg);
        }
    }

    fn reset_timer(&mut self) {
        self.engine.reset();
        self.push_log("타이머 초기화");
    }
}

// ── eframe::App impl ──────────────────────────────────────────────────────────

impl eframe::App for App {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        // Drain poller events
        self.drain_events();

        // Periodic CSV flush
        self.flush_csv();

        // Request repaint while running or while CSV/backup work is pending
        if self.engine.is_running() {
            ctx.request_repaint_after(Duration::from_millis(50));
        } else if self.csv_logger.has_pending_work() {
            ctx.request_repaint_after(Duration::from_secs(5));
        }

        // ── Error dialog ────────────────────────────────────────────────
        if let Some(msg) = self.error_msg.clone() {
            let mut open = true;
            egui::Window::new("입력 오류")
                .open(&mut open)
                .collapsible(false)
                .resizable(false)
                .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0])
                .show(ctx, |ui| {
                    ui.label(&msg);
                    if ui.button("확인").clicked() {
                        self.error_msg = None;
                    }
                });
            if !open {
                self.error_msg = None;
            }
        }

        egui::CentralPanel::default().show(ctx, |ui| {
            // ── Section 1: USR-W610 / PLC 통신 설정 ─────────────────────
            egui::Frame::group(ui.style()).show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.add_enabled_ui(!self.monitoring, |ui| {
                        ui.label("IP:");
                        ui.add(
                            egui::TextEdit::singleline(&mut self.host)
                                .desired_width(120.0),
                        );
                        ui.label("Port:");
                        ui.add(
                            egui::TextEdit::singleline(&mut self.port_str)
                                .desired_width(60.0),
                        );
                        ui.label("국번(0~31):");
                        ui.add(
                            egui::TextEdit::singleline(&mut self.station_str)
                                .desired_width(40.0),
                        );
                        ui.label("주기(ms):");
                        ui.add(
                            egui::TextEdit::singleline(&mut self.poll_ms_str)
                                .desired_width(50.0),
                        );
                    });

                    let btn_label = if self.monitoring { "중지" } else { "모니터링 시작" };
                    if ui.button(btn_label).clicked() {
                        if self.monitoring {
                            self.stop_monitoring();
                        } else {
                            self.start_monitoring(ctx);
                        }
                    }

                    ui.colored_label(self.status_color, &self.status_text);
                });
            });

            ui.add_space(6.0);

            // ── Section 2: 실시간 PLC 입출력 모니터 ────────────────────────
            egui::Frame::group(ui.style()).show(ui, |ui| {
                ui.label("실시간 PLC 입출력 모니터 (공장에서 접점 확인용)");
                ui.add_space(4.0);

                let snap = self.snapshot;

                // Row 1: P000~P00F
                ui.horizontal(|ui| {
                    ui.label("입력 (P000~P00F):");
                    for i in 0..16u32 {
                        let on = snap.is_some_and(|s| (s.p0 >> i) & 1 == 1);
                        let label = format!("{:02X}", i);
                        let bg = if on {
                            egui::Color32::from_rgb(0x2E, 0xCC, 0x71)
                        } else {
                            egui::Color32::from_rgb(0xE0, 0xE0, 0xE0)
                        };
                        let fg = if on {
                            egui::Color32::WHITE
                        } else {
                            egui::Color32::from_rgb(0x33, 0x33, 0x33)
                        };
                        let btn = egui::Button::new(
                            egui::RichText::new(&label).color(fg),
                        )
                        .fill(bg)
                        .min_size(egui::vec2(32.0, 22.0));
                        ui.add(btn);
                    }
                });

                // Row 2: P010~P01F
                ui.horizontal(|ui| {
                    ui.label("입력 (P010~P01F):");
                    for i in 0..16u32 {
                        let on = snap.is_some_and(|s| (s.p1 >> i) & 1 == 1);
                        let label = format!("{:02X}", 0x10 + i);
                        let bg = if on {
                            egui::Color32::from_rgb(0x2E, 0xCC, 0x71)
                        } else {
                            egui::Color32::from_rgb(0xE0, 0xE0, 0xE0)
                        };
                        let fg = if on {
                            egui::Color32::WHITE
                        } else {
                            egui::Color32::from_rgb(0x33, 0x33, 0x33)
                        };
                        let btn = egui::Button::new(
                            egui::RichText::new(&label).color(fg),
                        )
                        .fill(bg)
                        .min_size(egui::vec2(32.0, 22.0));
                        ui.add(btn);
                    }
                });

                // Row 3: P040~P04F
                ui.horizontal(|ui| {
                    ui.label("출력 (P040~P04F):");
                    for i in 0..16u32 {
                        let on = snap.is_some_and(|s| (s.p4 >> i) & 1 == 1);
                        let label = format!("{:02X}", 0x40 + i);
                        let bg = if on {
                            egui::Color32::from_rgb(0xFF, 0x8C, 0x00)
                        } else {
                            egui::Color32::from_rgb(0xE0, 0xE0, 0xE0)
                        };
                        let fg = if on {
                            egui::Color32::WHITE
                        } else {
                            egui::Color32::from_rgb(0x33, 0x33, 0x33)
                        };
                        let btn = egui::Button::new(
                            egui::RichText::new(&label).color(fg),
                        )
                        .fill(bg)
                        .min_size(egui::vec2(32.0, 22.0));
                        ui.add(btn);
                    }
                });

                // Row 4: D0001
                let d1_label = match self.d1_value {
                    Some(v) => format!("D0001 (공정 스텝): {}", v),
                    None => "D0001 (공정 스텝): -".to_string(),
                };
                ui.label(egui::RichText::new(d1_label).strong());
            });

            ui.add_space(6.0);

            // ── Section 3: 타이머 시작 / 종료 신호 설정 ───────────────────
            let prev_trigger = self.trigger_cfg.clone();
            egui::Frame::group(ui.style()).show(ui, |ui| {
                ui.label("타이머 시작 / 종료 신호 설정 (확인한 접점을 선택하세요)");
                ui.add_space(4.0);

                // Start signal
                ui.horizontal(|ui| {
                    ui.label("절단 시작 신호:");
                    let start_idx = self.trigger_cfg.start_bit_idx.min(protocol::ALL_BITS.len() - 1);
                    let mut sel = start_idx;
                    egui::ComboBox::from_id_salt("start_bit")
                        .selected_text(protocol::ALL_BITS[start_idx])
                        .show_ui(ui, |ui| {
                            for (i, name) in protocol::ALL_BITS.iter().enumerate() {
                                ui.selectable_value(&mut sel, i, *name);
                            }
                        });
                    self.trigger_cfg.start_bit_idx = sel;

                    ui.label("  Edge:");
                    let mut start_edge = self.trigger_cfg.start_edge;
                    egui::ComboBox::from_id_salt("start_edge")
                        .selected_text(start_edge.label())
                        .show_ui(ui, |ui| {
                            ui.selectable_value(
                                &mut start_edge,
                                TriggerEdge::OnRising,
                                "ON 될 때",
                            );
                            ui.selectable_value(
                                &mut start_edge,
                                TriggerEdge::OnFalling,
                                "OFF 될 때",
                            );
                        });
                    self.trigger_cfg.start_edge = start_edge;
                });

                // End signal
                ui.horizontal(|ui| {
                    ui.label("절단 종료 신호:");
                    let end_idx = self.trigger_cfg.end_bit_idx.min(protocol::ALL_BITS.len() - 1);
                    let mut sel2 = end_idx;
                    egui::ComboBox::from_id_salt("end_bit")
                        .selected_text(protocol::ALL_BITS[end_idx])
                        .show_ui(ui, |ui| {
                            for (i, name) in protocol::ALL_BITS.iter().enumerate() {
                                ui.selectable_value(&mut sel2, i, *name);
                            }
                        });
                    self.trigger_cfg.end_bit_idx = sel2;

                    ui.label("  Edge:");
                    let mut end_edge = self.trigger_cfg.end_edge;
                    egui::ComboBox::from_id_salt("end_edge")
                        .selected_text(end_edge.label())
                        .show_ui(ui, |ui| {
                            ui.selectable_value(
                                &mut end_edge,
                                TriggerEdge::OnFalling,
                                "OFF 될 때",
                            );
                            ui.selectable_value(
                                &mut end_edge,
                                TriggerEdge::OnRising,
                                "ON 될 때",
                            );
                        });
                    self.trigger_cfg.end_edge = end_edge;
                });

                ui.checkbox(
                    &mut self.trigger_cfg.auto_enabled,
                    "자동 측정 활성화",
                );
            });
            if self.trigger_cfg != prev_trigger {
                self.persist_config();
            }

            ui.add_space(6.0);

            // ── Section 4: 절단 타이머 ────────────────────────────────────
            egui::Frame::group(ui.style()).show(ui, |ui| {
                ui.vertical_centered(|ui| {
                    let phase = self.engine.phase();
                    let phase_color = match phase {
                        cutting_timer::timer::TimerPhase::Idle => {
                            egui::Color32::from_rgb(0x55, 0x55, 0x55)
                        }
                        cutting_timer::timer::TimerPhase::Running => {
                            egui::Color32::from_rgb(0x0A, 0x7D, 0x2C)
                        }
                        cutting_timer::timer::TimerPhase::Completed => {
                            egui::Color32::from_rgb(0x1F, 0x4E, 0x79)
                        }
                    };
                    ui.colored_label(phase_color, phase.label());

                    let elapsed = self.engine.display_elapsed_secs();
                    ui.label(
                        egui::RichText::new(format!("{:.2} 초", elapsed))
                            .size(38.0)
                            .strong()
                            .color(egui::Color32::from_rgb(0x1A, 0x1A, 0x1A)),
                    );

                    ui.horizontal(|ui| {
                        if ui.button("수동 START").clicked() {
                            self.manual_start();
                        }
                        ui.add_space(8.0);
                        if ui.button("수동 END").clicked() {
                            self.manual_end();
                        }
                        ui.add_space(8.0);
                        if ui.button("초기화").clicked() {
                            self.reset_timer();
                        }
                    });
                });
            });

            ui.add_space(6.0);

            // ── Section 5: 절단 시간 기록 ──────────────────────────────────
            egui::Frame::group(ui.style()).show(ui, |ui| {
                ui.label(format!(
                    "절단 시간 기록 — 누적 {}회 (cutting_log.csv 자동 저장)",
                    self.engine.cut_count()
                ));
                ui.add_space(4.0);

                // Fixed table header (outside ScrollArea::show_rows so virtual row offsets stay exact)
                ui.horizontal(|ui| {
                    ui.add_sized(
                        [80.0, 22.0],
                        egui::Label::new(egui::RichText::new("회차").strong()),
                    );
                    ui.add_sized(
                        [160.0, 22.0],
                        egui::Label::new(egui::RichText::new("시작 시각").strong()),
                    );
                    ui.add_sized(
                        [160.0, 22.0],
                        egui::Label::new(egui::RichText::new("종료 시각").strong()),
                    );
                    ui.add_sized(
                        [100.0, 22.0],
                        egui::Label::new(egui::RichText::new("절단 시간").strong()),
                    );
                });
                ui.separator();

                let history = self.engine.history();
                let table_height = 152.0;
                egui::ScrollArea::vertical()
                    .id_salt("history_scroll")
                    .max_height(table_height)
                    .show_rows(
                        ui,
                        24.0,
                        history.len(),
                        |ui, row_range| {
                            for idx in row_range {
                                let row = &history[idx];
                                ui.horizontal(|ui| {
                                    ui.add_sized(
                                        [80.0, 22.0],
                                        egui::Label::new(format!("{}", row.count)),
                                    );
                                    ui.add_sized(
                                        [160.0, 22.0],
                                        egui::Label::new(&row.start_wall),
                                    );
                                    ui.add_sized(
                                        [160.0, 22.0],
                                        egui::Label::new(&row.end_wall),
                                    );
                                    ui.add_sized(
                                        [100.0, 22.0],
                                        egui::Label::new(format!(
                                            "{:.2} 초",
                                            row.elapsed_secs
                                        )),
                                    );
                                });
                            }
                        },
                    );
            });

            ui.add_space(6.0);

            // ── Section 6: 통신 로그 ───────────────────────────────────────
            egui::Frame::group(ui.style()).show(ui, |ui| {
                ui.label("통신 로그");
                ui.add_space(4.0);

                let mut log_text = String::new();
                for (i, line) in self.comm_log.iter().enumerate() {
                    if i > 0 {
                        log_text.push('\n');
                    }
                    log_text.push_str(line);
                }
                egui::ScrollArea::vertical()
                    .id_salt("comm_log_scroll")
                    .max_height(120.0)
                    .stick_to_bottom(true)
                    .show(ui, |ui| {
                        ui.add(
                            egui::Label::new(
                                egui::RichText::new(&log_text)
                                    .monospace()
                                    .size(12.0),
                            )
                            .wrap(),
                        );
                    });
            });
        });
    }

    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        self.persist_config();
        self.session_id += 1;
        self.active_session.store(self.session_id, Ordering::Relaxed);
        if let Some(h) = self.poller_handle.take() {
            h.stop();
        }
        self.csv_logger.flush_or_backup();
    }
}

// ── Korean font loading ───────────────────────────────────────────────────────

fn load_korean_font(ctx: &egui::Context) {
    let font_paths = [
        r"C:\Windows\Fonts\malgun.ttf",
        r"C:\Windows\Fonts\gulim.ttc",
        r"C:\Windows\Fonts\batang.ttc",
    ];

    let mut font_data: Option<Vec<u8>> = None;
    for path in &font_paths {
        if let Ok(data) = std::fs::read(path) {
            font_data = Some(data);
            break;
        }
    }

    let mut fonts = egui::FontDefinitions::default();

    if let Some(data) = font_data {
        fonts.font_data.insert(
            "korean".to_owned(),
            egui::FontData::from_owned(data),
        );

        // Push Korean font onto Proportional family (after defaults)
        if let Some(fam) = fonts
            .families
            .get_mut(&egui::FontFamily::Proportional)
        {
            fam.push("korean".to_owned());
        }

        // Push Korean font onto Monospace family (after defaults)
        if let Some(fam) = fonts
            .families
            .get_mut(&egui::FontFamily::Monospace)
        {
            fam.push("korean".to_owned());
        }
    }

    ctx.set_fonts(fonts);
}

// ── main ──────────────────────────────────────────────────────────────────────

fn main() -> eframe::Result<()> {
    let cli = Cli::parse();

    let log_path = match &cli.log_file {
        Some(p) => PathBuf::from(p),
        None => csv_logger::default_log_path(),
    };

    let config_path = match &cli.config_file {
        Some(p) => PathBuf::from(p),
        None => config::default_config_path(),
    };

    let app = App::new(log_path, config_path);

    let viewport = egui::ViewportBuilder::default()
        .with_title("MASTER-K80S 절단 시간 측정기 (USR-W610)")
        .with_inner_size([780.0, 760.0])
        .with_min_inner_size([720.0, 660.0])
        .with_resizable(true);

    let native_options = eframe::NativeOptions {
        viewport,
        ..eframe::NativeOptions::default()
    };

    eframe::run_native(
        "MASTER-K80S 절단 시간 측정기 (USR-W610)",
        native_options,
        Box::new(move |cc| {
            cc.egui_ctx.set_visuals(egui::Visuals::light());
            load_korean_font(&cc.egui_ctx);
            Ok(Box::new(app))
        }),
    )
}
