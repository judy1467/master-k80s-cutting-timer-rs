#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]
// main.rs — MASTER-K80S 절단 시간 측정기 (USR-W610)

use std::collections::{BTreeMap, VecDeque};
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
    CuttingTimerEngine, SignalCondition, TriggerConfig, TriggerEdge, TriggerOutcome,
};

const MAX_COMM_LOG_LINES: usize = 300;
const SHORT_CUT_COLOR: egui::Color32 = egui::Color32::from_rgb(0xD3, 0x2F, 0x2F);
const DISC_ALERT_BG: egui::Color32 = egui::Color32::from_rgb(0xB7, 0x1C, 0x1C);
const COMPLETE_ALERT_BG: egui::Color32 = egui::Color32::from_rgb(0xFB, 0xC0, 0x2D);
const COMPLETE_ALERT_TEXT: egui::Color32 = egui::Color32::from_rgb(0x1A, 0x1A, 0x1A);
const COMPLETE_ALERT_FG: egui::Color32 = egui::Color32::from_rgb(0xB2, 0x6A, 0x00);
const RUNNING_CARD_BG: egui::Color32 = egui::Color32::from_rgb(0x0D, 0x47, 0xA1);
const IDLE_CARD_BG: egui::Color32 = egui::Color32::from_rgb(0x42, 0x42, 0x42);

// ── CLI ───────────────────────────────────────────────────────────────────────

#[derive(Parser)]
#[command(name = "cutting_timer")]
struct Cli {
    #[arg(long)]
    log_file: Option<String>,

    #[arg(long)]
    config_file: Option<String>,
}

// ── Per-station runtime state ───────────────────────────────────────────────

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StationLinkState {
    Waiting,
    Ok,
    Warn,
}

struct StationState {
    station: u8,
    link: StationLinkState,
    snapshot: Option<PlcSnapshot>,
    d1_value: Option<u16>,
    trigger_cfg: TriggerConfig,
    engine: CuttingTimerEngine,
    warn_repeat_cnt: u32,
    last_warn_msg: String,
    disc_replace_active: bool,
    cut_complete_active: bool,
    counter_reset_active: Option<bool>,
}

impl StationState {
    fn new(station: u8, initial_count: u64, trigger_cfg: TriggerConfig) -> Self {
        Self {
            station,
            link: StationLinkState::Waiting,
            snapshot: None,
            d1_value: None,
            trigger_cfg,
            engine: CuttingTimerEngine::new(initial_count),
            warn_repeat_cnt: 0,
            last_warn_msg: String::new(),
            disc_replace_active: false,
            cut_complete_active: false,
            counter_reset_active: None,
        }
    }

    fn reset_link_warn(&mut self) {
        self.warn_repeat_cnt = 0;
        self.last_warn_msg.clear();
    }
}

// ── App state ─────────────────────────────────────────────────────────────────

struct App {
    // config persistence
    config_path: PathBuf,
    base_log_path: PathBuf,
    saved_config: AppConfig,

    // unified CSV logger (all stations in one file with 국번 column)
    csv_logger: CsvLogger,
    csv_filename: String,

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
    last_reconnect_msg: String,

    // per-station states (sorted by station ID)
    stations: BTreeMap<u8, StationState>,
    selected_station: u8,

    // comm log
    comm_log: VecDeque<String>,
    comm_log_text: String,

    // csv flush timer
    last_csv_flush: Instant,

    // error dialog
    error_msg: Option<String>,

    // big-monitor dashboard / fullscreen
    dashboard: bool,
    fullscreen: bool,
}

impl App {
    fn new(log_path: PathBuf, config_path: PathBuf) -> Self {
        let saved_config = AppConfig::load(&config_path);
        let station_list = if saved_config.stations.is_empty() {
            vec![protocol::DEFAULT_STATION]
        } else {
            saved_config.stations.clone()
        };
        let selected_station = station_list[0];

        let csv_filename = log_path
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("cutting_log.csv")
            .to_string();
        let mut csv_logger = CsvLogger::new(log_path.clone());
        let backup_notice = csv_logger.recover_backup();
        let last_rows = csv_logger::load_latest_rows_with_backup(&log_path);

        let mut stations = BTreeMap::new();
        for &st in &station_list {
            let init_cnt = last_rows.get(&st).map(|r| r.count).unwrap_or(0);
            let trig = saved_config.trigger_for(st);
            let mut state = StationState::new(st, init_cnt, trig);
            if let Some(r) = last_rows.get(&st) {
                state.engine.seed_last_record(cutting_timer::timer::CutRecord {
                    count: r.count,
                    start_wall: r.start_wall.clone(),
                    end_wall: r.end_wall.clone(),
                    elapsed_secs: r.elapsed_secs,
                });
            }
            stations.insert(st, state);
        }

        let mut app = Self {
            config_path,
            base_log_path: log_path,
            csv_logger,
            csv_filename,
            host: saved_config.host.clone(),
            port_str: saved_config.port.to_string(),
            station_str: protocol::format_stations(&station_list),
            poll_ms_str: saved_config.poll_ms.to_string(),
            monitoring: false,
            active_session: Arc::new(AtomicU64::new(0)),
            session_id: 0,
            poller_handle: None,
            rx: None,
            status_text: "대기".to_string(),
            status_color: egui::Color32::from_rgb(0xCC, 0x00, 0x00),
            last_reconnect_msg: String::new(),
            stations,
            selected_station,
            saved_config,
            comm_log: VecDeque::with_capacity(MAX_COMM_LOG_LINES),
            comm_log_text: String::new(),
            last_csv_flush: Instant::now(),
            error_msg: None,
            dashboard: false,
            fullscreen: false,
        };

        if let Some(msg) = backup_notice {
            app.push_log(&msg);
        }

        app
    }

    fn reconcile_stations(&mut self, station_list: &[u8]) {
        self.stations.retain(|st, _| station_list.contains(st));

        let missing: Vec<u8> = station_list
            .iter()
            .copied()
            .filter(|st| !self.stations.contains_key(st))
            .collect();

        if !missing.is_empty() {
            let last_rows = csv_logger::load_latest_rows_with_backup(&self.base_log_path);
            for st in missing {
                let init_cnt = last_rows.get(&st).map(|r| r.count).unwrap_or(0);
                let trig = self.saved_config.trigger_for(st);
                let mut state = StationState::new(st, init_cnt, trig);
                if let Some(r) = last_rows.get(&st) {
                    state.engine.seed_last_record(cutting_timer::timer::CutRecord {
                        count: r.count,
                        start_wall: r.start_wall.clone(),
                        end_wall: r.end_wall.clone(),
                        elapsed_secs: r.elapsed_secs,
                    });
                }
                self.stations.insert(st, state);
            }
        }

        if !self.stations.contains_key(&self.selected_station) {
            self.selected_station = station_list[0];
        }
    }

    fn is_multi_station(&self) -> bool {
        self.stations.len() > 1
    }

    fn set_fullscreen(&mut self, ctx: &egui::Context, on: bool) {
        self.fullscreen = on;
        ctx.send_viewport_cmd(egui::ViewportCommand::Fullscreen(on));
    }

    /// Big-monitor dashboard: one card per station showing the last cut time.
    fn draw_dashboard(&self, ui: &mut egui::Ui) {
        let rect = ui.available_rect_before_wrap();
        ui.allocate_rect(rect, egui::Sense::hover());
        let painter = ui.painter_at(rect);

        let n = self.stations.len().max(1);
        let gap = 10.0_f32;
        let (w, h) = (rect.width().max(1.0), rect.height().max(1.0));
        let mut best_cols = 1usize;
        let mut best_score = f32::MAX;
        for cols in 1..=n {
            let rows = n.div_ceil(cols);
            let cw = (w - gap * (cols as f32 - 1.0)) / cols as f32;
            let ch = (h - gap * (rows as f32 - 1.0)) / rows as f32;
            if cw <= 0.0 || ch <= 0.0 {
                continue;
            }
            let score = ((cw / ch) - 1.6).abs();
            if score < best_score {
                best_score = score;
                best_cols = cols;
            }
        }
        let cols = best_cols;
        let rows = n.div_ceil(cols);
        let cw = (w - gap * (cols as f32 - 1.0)) / cols as f32;
        let ch = (h - gap * (rows as f32 - 1.0)) / rows as f32;

        for (i, st) in self.stations.values().enumerate() {
            let (r, c) = (i / cols, i % cols);
            let min = egui::pos2(
                rect.left() + c as f32 * (cw + gap),
                rect.top() + r as f32 * (ch + gap),
            );
            let card = egui::Rect::from_min_size(min, egui::vec2(cw, ch));
            let running = st.engine.is_running();
            let disc_replace = st.disc_replace_active;
            let cut_complete = st.cut_complete_active;
            let bg = if disc_replace {
                DISC_ALERT_BG
            } else if cut_complete {
                COMPLETE_ALERT_BG
            } else if running {
                RUNNING_CARD_BG
            } else {
                IDLE_CARD_BG
            };
            painter.rect_filled(card, 12.0, bg);

            let white = egui::Color32::WHITE;
            let is_light_bg = !disc_replace && cut_complete;
            let fg_primary = if is_light_bg {
                COMPLETE_ALERT_TEXT
            } else {
                white
            };
            let fg_soft = if is_light_bg {
                egui::Color32::from_rgba_unmultiplied(0x1A, 0x1A, 0x1A, 200)
            } else {
                egui::Color32::from_rgba_unmultiplied(255, 255, 255, 200)
            };

            let pad_x = (cw * 0.045).clamp(10.0, 42.0);
            let pad_y = (ch * 0.035).clamp(8.0, 32.0);
            let inner_w = (cw - pad_x * 2.0).max(20.0);

            let fit_font = |text: &str, desired: f32, max_w: f32, min_sz: f32| -> f32 {
                let g = painter.layout_no_wrap(
                    text.to_string(),
                    egui::FontId::proportional(desired),
                    fg_primary,
                );
                if g.size().x > max_w && g.size().x > 0.0 {
                    (desired * (max_w / g.size().x) * 0.98).clamp(min_sz, desired)
                } else {
                    desired
                }
            };

            let station_label = format!("국번 {:02}", st.station);
            let count_label = format!("카운트 {}회", st.engine.cut_count());
            let mut header_font = (ch * 0.135).min(cw * 0.135).clamp(12.0, 88.0);
            let g_left = painter.layout_no_wrap(
                station_label.clone(),
                egui::FontId::proportional(header_font),
                fg_primary,
            );
            let g_right = painter.layout_no_wrap(
                count_label.clone(),
                egui::FontId::proportional(header_font),
                fg_primary,
            );
            let min_header_gap = (cw * 0.04).clamp(12.0, 40.0);
            let header_total = g_left.size().x + min_header_gap + g_right.size().x;
            if header_total > inner_w && header_total > 0.0 {
                let ratio = (inner_w / header_total) * 0.98;
                header_font = (header_font * ratio).clamp(11.0, header_font);
            }

            painter.text(
                card.left_top() + egui::vec2(pad_x, pad_y),
                egui::Align2::LEFT_TOP,
                station_label,
                egui::FontId::proportional(header_font),
                fg_primary,
            );
            painter.text(
                card.right_top() + egui::vec2(-pad_x, pad_y),
                egui::Align2::RIGHT_TOP,
                count_label,
                egui::FontId::proportional(header_font),
                fg_primary,
            );

            let last_cut = st.engine.last_cut();
            let sub_text = if disc_replace {
                let summary = st.trigger_cfg.disc_conditions_summary();
                let mut text = if summary.is_empty() {
                    "디스크 교체 센서 감지".to_string()
                } else {
                    format!("디스크 교체 조건 만족 ({})", summary)
                };
                if cut_complete {
                    text.push_str(" · 절단 완료");
                }
                text
            } else if cut_complete {
                let summary = st.trigger_cfg.complete_conditions_summary();
                if summary.is_empty() {
                    "소재 전량 절단 완료 센서 감지".to_string()
                } else {
                    format!("소재 전량 절단 완료 ({})", summary)
                }
            } else {
                match (running, last_cut) {
                    (true, Some(last)) => {
                        let end_time = last.end_wall.split_whitespace().last().unwrap_or("");
                        format!("측정 중... · 직전 종료 {}", end_time)
                    }
                    (true, None) => "측정 중... · 이전 절단 기록 없음".to_string(),
                    (false, Some(last)) => {
                        let end_time = last.end_wall.split_whitespace().last().unwrap_or("");
                        format!("직전 절단 종료 {}", end_time)
                    }
                    (false, None) => "절단 기록 없음".to_string(),
                }
            };

            let bottom_text = if st.link == StationLinkState::Warn {
                format!("⚠ 응답 없음 (마지막 값 표시) — {}", sub_text)
            } else {
                sub_text
            };
            let desired_bottom = (ch * 0.068).min(cw * 0.068).clamp(10.0, 44.0);
            let bottom_font = fit_font(&bottom_text, desired_bottom, inner_w, 9.0);
            let bottom_top = card.bottom() - pad_y - bottom_font;
            painter.text(
                card.center_bottom() + egui::vec2(0.0, -pad_y),
                egui::Align2::CENTER_BOTTOM,
                bottom_text,
                egui::FontId::proportional(bottom_font),
                fg_soft,
            );

            let center_pos = card.center() + egui::vec2(0.0, ch * 0.03);
            if disc_replace {
                let desired_alert = (ch * 0.28).min(cw * 0.22).clamp(16.0, 240.0);
                let disc_font = fit_font("디스크 교체", desired_alert, inner_w, 14.0);
                painter.text(
                    center_pos,
                    egui::Align2::CENTER_CENTER,
                    "디스크 교체",
                    egui::FontId::proportional(disc_font),
                    fg_primary,
                );
            } else if cut_complete {
                let desired_alert = (ch * 0.28).min(cw * 0.22).clamp(16.0, 240.0);
                let complete_font = fit_font("절단 완료", desired_alert, inner_w, 14.0);
                painter.text(
                    center_pos,
                    egui::Align2::CENTER_CENTER,
                    "절단 완료",
                    egui::FontId::proportional(complete_font),
                    fg_primary,
                );
            } else {
                let (main_label, is_short) = match last_cut {
                    Some(last) => (
                        format!("{:.2} 초", last.elapsed_secs),
                        cutting_timer::timer::is_short_cut(last.elapsed_secs),
                    ),
                    None => ("- 초".to_string(), false),
                };

                let desired_big = (ch * 0.34).min(cw * 0.24).clamp(16.0, 320.0);
                let big = if is_short {
                    // Account for horizontal pill padding (0.16 * big on each side)
                    let probe = painter.layout_no_wrap(
                        main_label.clone(),
                        egui::FontId::proportional(desired_big),
                        SHORT_CUT_COLOR,
                    );
                    let pill_w = probe.size().x + desired_big * 0.32;
                    let max_pill_w = cw * 0.90;
                    if pill_w > max_pill_w && pill_w > 0.0 {
                        (desired_big * (max_pill_w / pill_w) * 0.98).clamp(14.0, desired_big)
                    } else {
                        desired_big
                    }
                } else {
                    fit_font(&main_label, desired_big, inner_w, 14.0)
                };

                let big_center = egui::pos2(card.center().x, card.top() + ch * 0.45);
                let pill_pad_y = big * 0.06;
                let main_bottom = if is_short {
                    let galley = painter.layout_no_wrap(
                        main_label,
                        egui::FontId::proportional(big),
                        SHORT_CUT_COLOR,
                    );
                    let pad = egui::vec2(big * 0.16, pill_pad_y);
                    let max_rect = card.shrink2(egui::vec2(pad_x * 0.5, 0.0));
                    let pill_size = egui::vec2(
                        (galley.size().x + pad.x * 2.0).min(max_rect.width()),
                        galley.size().y + pad.y * 2.0,
                    );
                    let pill = egui::Rect::from_center_size(big_center, pill_size);
                    painter.rect_filled(pill, (big * 0.16).clamp(6.0, 24.0), white);
                    painter.galley(
                        pill.center() - galley.size() * 0.5,
                        galley,
                        SHORT_CUT_COLOR,
                    );
                    pill.bottom()
                } else {
                    let galley = painter.layout_no_wrap(
                        main_label,
                        egui::FontId::proportional(big),
                        fg_primary,
                    );
                    let g_size = galley.size();
                    painter.galley(big_center - g_size * 0.5, galley, fg_primary);
                    big_center.y + g_size.y * 0.5
                };

                let (live_label, live_color) =
                    if let Some(live_secs) = st.engine.current_elapsed_secs() {
                        (
                            format!("▶ 실시간 {:.1} 초", live_secs),
                            egui::Color32::from_rgb(0xFF, 0xF5, 0x9D),
                        )
                    } else {
                        ("실시간 0.0 초".to_string(), fg_soft)
                    };
                let desired_live = (big * 0.42).min(ch * 0.10).clamp(11.0, 68.0);
                let live_font = fit_font(&live_label, desired_live, inner_w, 10.0);
                let live_gap = (ch * 0.035).clamp(8.0, 28.0);
                let max_live_y = bottom_top - (ch * 0.03).clamp(6.0, 24.0) - live_font * 0.5;
                let live_y = (main_bottom + live_gap + live_font * 0.5).min(max_live_y);
                painter.text(
                    egui::pos2(card.center().x, live_y),
                    egui::Align2::CENTER_CENTER,
                    live_label,
                    egui::FontId::proportional(live_font),
                    live_color,
                );
            }
        }
    }

    fn format_station_prefix(&self, station: u8) -> String {
        if self.is_multi_station() {
            format!("[국번 {:02}] ", station)
        } else {
            String::new()
        }
    }

    fn push_log(&mut self, msg: &str) {
        let now = Local::now();
        let line = format!("[{}] {}", now.format("%H:%M:%S"), msg);
        if self.comm_log.len() >= MAX_COMM_LOG_LINES {
            self.comm_log.pop_front();
            self.comm_log.push_back(line);
            self.comm_log_text.clear();
            for (i, entry) in self.comm_log.iter().enumerate() {
                if i > 0 {
                    self.comm_log_text.push('\n');
                }
                self.comm_log_text.push_str(entry);
            }
        } else {
            if !self.comm_log_text.is_empty() {
                self.comm_log_text.push('\n');
            }
            self.comm_log_text.push_str(&line);
            self.comm_log.push_back(line);
        }
    }

    fn persist_config(&mut self) {
        if let Ok(poll_cfg) = poller::validate_inputs(
            &self.host,
            &self.port_str,
            &self.station_str,
            &self.poll_ms_str,
        ) {
            self.saved_config.host = poll_cfg.host;
            self.saved_config.port = poll_cfg.port;
            self.saved_config.stations = poll_cfg.stations;
            self.saved_config.poll_ms = poll_cfg.poll_ms;
        }
        for (&st, state) in &self.stations {
            self.saved_config.set_trigger_for(st, state.trigger_cfg.clone());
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
        self.station_str = protocol::format_stations(&cfg.stations);
        self.poll_ms_str = cfg.poll_ms.to_string();

        let current_keys: Vec<u8> = self.stations.keys().copied().collect();
        if current_keys != cfg.stations {
            self.reconcile_stations(&cfg.stations);
        }
        self.persist_config();

        if let Some(h) = self.poller_handle.take() {
            h.stop();
        }
        self.session_id += 1;
        let sid = self.session_id;
        self.active_session.store(sid, Ordering::Relaxed);
        for st in self.stations.values_mut() {
            st.engine.clear_prev_bits();
            st.counter_reset_active = None;
            st.link = StationLinkState::Waiting;
            st.reset_link_warn();
        }

        let (tx, rx) = mpsc::channel();
        let repaint_ctx = ctx.clone();
        let handle = PollerHandle::start(
            cfg.clone(),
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
        self.last_reconnect_msg.clear();
        if cfg.stations.len() == 1 {
            self.push_log("모니터링 시작");
        } else {
            self.push_log(&format!(
                "순차 모니터링 시작 ({}대: 국번 {})",
                cfg.stations.len(),
                protocol::format_stations(&cfg.stations)
            ));
        }
    }

    fn stop_monitoring(&mut self) {
        self.session_id += 1;
        self.active_session.store(self.session_id, Ordering::Relaxed);
        if let Some(h) = self.poller_handle.take() {
            h.stop();
        }
        self.rx = None;
        let mut logs = Vec::new();
        let is_multi = self.is_multi_station();
        for st in self.stations.values_mut() {
            st.link = StationLinkState::Waiting;
            st.disc_replace_active = false;
            st.cut_complete_active = false;
            st.counter_reset_active = None;
            if let Some(abort_msg) = st.engine.abort_auto_if_running("모니터링 중지") {
                logs.push(if is_multi {
                    format!("[국번 {:02}] {}", st.station, abort_msg)
                } else {
                    abort_msg
                });
            } else {
                st.engine.clear_prev_bits();
            }
        }
        for msg in logs {
            self.push_log(&msg);
        }
        self.monitoring = false;
        self.status_text = "연결 안 됨".to_string();
        self.status_color = egui::Color32::from_rgb(0xCC, 0x00, 0x00);
        self.push_log("모니터링 중지");
    }

    fn record_cut_for(
        &mut self,
        station: u8,
        rec: cutting_timer::timer::CutRecord,
        log_msg: &str,
    ) {
        let prefix = self.format_station_prefix(station);
        self.push_log(&format!("{}{}", prefix, log_msg));
        let row = CsvRow {
            station,
            count: rec.count,
            start_wall: rec.start_wall,
            end_wall: rec.end_wall,
            elapsed_secs: rec.elapsed_secs,
        };
        if let Some(m) = self.csv_logger.enqueue_and_flush(row) {
            self.push_log(&m);
        }
    }

    fn update_overall_status(&mut self) {
        if !self.monitoring {
            return;
        }
        let total = self.stations.len();
        let ok_cnt = self
            .stations
            .values()
            .filter(|s| s.link == StationLinkState::Ok)
            .count();
        let warn_cnt = self
            .stations
            .values()
            .filter(|s| s.link == StationLinkState::Warn)
            .count();

        if total == 1 {
            if let Some(st) = self.stations.values().next() {
                match st.link {
                    StationLinkState::Ok => {
                        self.status_text = "모니터링 중".to_string();
                        self.status_color = egui::Color32::from_rgb(0x27, 0xAE, 0x60);
                    }
                    StationLinkState::Warn => {
                        self.status_text = if st.warn_repeat_cnt > 1 {
                            format!("응답 지연 ({})", st.warn_repeat_cnt)
                        } else {
                            "통신 주의".to_string()
                        };
                        self.status_color = egui::Color32::from_rgb(0xE6, 0x7E, 0x22);
                    }
                    StationLinkState::Waiting => {
                        self.status_text = "모니터링 중".to_string();
                        self.status_color = egui::Color32::from_rgb(0x27, 0xAE, 0x60);
                    }
                }
            }
        } else if warn_cnt == 0 {
            self.status_text = format!("정상 {}/{}", ok_cnt, total);
            self.status_color = egui::Color32::from_rgb(0x27, 0xAE, 0x60);
        } else {
            self.status_text = format!("정상 {}/{} (주의 {})", ok_cnt, total, warn_cnt);
            self.status_color = egui::Color32::from_rgb(0xE6, 0x7E, 0x22);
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
                    for st in self.stations.values_mut() {
                        st.disc_replace_active = false;
                        st.cut_complete_active = false;
                        st.counter_reset_active = None;
                        st.engine.clear_prev_bits();
                        st.reset_link_warn();
                    }
                    self.last_reconnect_msg.clear();
                    self.status_text = "모니터링 중".to_string();
                    self.status_color = egui::Color32::from_rgb(0x27, 0xAE, 0x60);
                    self.push_log(&format!("연결 성공 ({})", detail));
                }
                PollerEvent::Data {
                    station, snapshot, ..
                } => {
                    let prefix = self.format_station_prefix(station);
                    let mut recovered = false;
                    let mut disc_log = None;
                    let mut complete_log = None;
                    let mut counter_reset_log = None;
                    let outcome = if let Some(st) = self.stations.get_mut(&station) {
                        if st.warn_repeat_cnt > 0 {
                            recovered = true;
                            st.reset_link_warn();
                        }
                        st.link = StationLinkState::Ok;
                        st.snapshot = Some(snapshot);
                        st.d1_value = Some(snapshot.d1);
                        let disc_now = st.trigger_cfg.is_disc_replace(Some(&snapshot));
                        if disc_now != st.disc_replace_active {
                            st.disc_replace_active = disc_now;
                            let summary = st.trigger_cfg.disc_conditions_summary();
                            let detail = if summary.is_empty() {
                                "센서".to_string()
                            } else {
                                summary
                            };
                            disc_log = Some(if disc_now {
                                format!("{}⚠ 디스크 교체 신호 감지 ({})", prefix, detail)
                            } else {
                                format!("{}디스크 교체 신호 해제 ({})", prefix, detail)
                            });
                        }
                        let complete_now = st.trigger_cfg.is_cut_complete(Some(&snapshot));
                        if complete_now != st.cut_complete_active {
                            st.cut_complete_active = complete_now;
                            let summary = st.trigger_cfg.complete_conditions_summary();
                            let detail = if summary.is_empty() {
                                "센서".to_string()
                            } else {
                                summary
                            };
                            complete_log = Some(if complete_now {
                                format!("{}■ 소재 전량 절단 완료 감지 ({})", prefix, detail)
                            } else {
                                format!("{}소재 전량 절단 완료 해제 ({})", prefix, detail)
                            });
                        }
                        let reset_now = st.trigger_cfg.is_counter_reset(Some(&snapshot));
                        let trigger_reset =
                            matches!(st.counter_reset_active, Some(false)) && reset_now;
                        st.counter_reset_active = Some(reset_now);
                        if trigger_reset {
                            let prev_cnt = st.engine.reset_count();
                            let summary = st.trigger_cfg.counter_reset_conditions_summary();
                            let detail = if summary.is_empty() {
                                "버튼".to_string()
                            } else {
                                summary
                            };
                            counter_reset_log = Some(if prev_cnt > 0 {
                                format!(
                                    "{}↺ 카운터 초기화 신호 감지 ({}) — 카운트 {} → 0 초기화",
                                    prefix, detail, prev_cnt
                                )
                            } else {
                                format!(
                                    "{}↺ 카운터 초기화 신호 감지 ({}) — 카운트 0",
                                    prefix, detail
                                )
                            });
                        }
                        let bits = snapshot.to_bit_map();
                        st.engine.process_bits(bits, &st.trigger_cfg)
                    } else {
                        TriggerOutcome::None
                    };

                    if recovered {
                        self.push_log(&format!("{}PLC 통신 정상 복구됨", prefix));
                    }
                    if let Some(msg) = disc_log {
                        self.push_log(&msg);
                    }
                    if let Some(msg) = complete_log {
                        self.push_log(&msg);
                    }
                    if let Some(msg) = counter_reset_log {
                        self.push_log(&msg);
                    }
                    self.update_overall_status();

                    match outcome {
                        TriggerOutcome::Started(msg) => {
                            self.push_log(&format!("{}{}", prefix, msg));
                        }
                        TriggerOutcome::Stopped(rec, msg) => {
                            self.record_cut_for(station, rec, &msg);
                        }
                        TriggerOutcome::Aborted(msg) => {
                            self.push_log(&format!("{}{}", prefix, msg));
                        }
                        TriggerOutcome::None => {}
                    }
                }
                PollerEvent::Warn {
                    station, message, ..
                } => {
                    let prefix = self.format_station_prefix(station);
                    let mut log_warn = None;
                    let mut abort_log = None;
                    if let Some(st) = self.stations.get_mut(&station) {
                        st.link = StationLinkState::Warn;
                        st.counter_reset_active = None;
                        if let Some(abort_msg) = st.engine.abort_auto_if_running("PLC 응답 없음") {
                            abort_log = Some(format!("{}{}", prefix, abort_msg));
                        } else {
                            st.engine.clear_prev_bits();
                        }
                        if message == st.last_warn_msg {
                            st.warn_repeat_cnt += 1;
                        } else {
                            st.warn_repeat_cnt = 1;
                            st.last_warn_msg = message.clone();
                            log_warn = Some(format!("{}주의: {}", prefix, message));
                        }
                    }
                    if let Some(msg) = abort_log {
                        self.push_log(&msg);
                    }
                    if let Some(msg) = log_warn {
                        self.push_log(&msg);
                    }
                    self.update_overall_status();
                }
                PollerEvent::Reconnecting { message, .. } => {
                    let is_multi = self.is_multi_station();
                    let mut abort_logs = Vec::new();
                    for st in self.stations.values_mut() {
                        st.link = StationLinkState::Waiting;
                        st.disc_replace_active = false;
                        st.cut_complete_active = false;
                        st.counter_reset_active = None;
                        if let Some(abort_msg) = st.engine.abort_auto_if_running("통신 끊김") {
                            abort_logs.push(if is_multi {
                                format!("[국번 {:02}] {}", st.station, abort_msg)
                            } else {
                                abort_msg
                            });
                        } else {
                            st.engine.clear_prev_bits();
                        }
                    }
                    for msg in abort_logs {
                        self.push_log(&msg);
                    }
                    self.status_text = "재연결 대기...".to_string();
                    self.status_color = egui::Color32::from_rgb(0xE6, 0x7E, 0x22);
                    if message != self.last_reconnect_msg {
                        self.push_log(&message);
                        self.last_reconnect_msg = message;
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

    fn any_timer_running(&self) -> bool {
        self.stations.values().any(|s| s.engine.is_running())
    }

    fn any_csv_pending(&self) -> bool {
        self.csv_logger.has_pending_work()
    }

    fn manual_start(&mut self) {
        let sel = self.selected_station;
        let prefix = self.format_station_prefix(sel);
        let msg = self
            .stations
            .get_mut(&sel)
            .and_then(|s| s.engine.start_manual());
        if let Some(m) = msg {
            self.push_log(&format!("{}{}", prefix, m));
        }
    }

    fn manual_end(&mut self) {
        let sel = self.selected_station;
        let res = self
            .stations
            .get_mut(&sel)
            .and_then(|s| s.engine.stop_manual());
        if let Some((rec, msg)) = res {
            self.record_cut_for(sel, rec, &msg);
        }
    }

    fn reset_timer(&mut self) {
        let sel = self.selected_station;
        let prefix = self.format_station_prefix(sel);
        if let Some(s) = self.stations.get_mut(&sel) {
            s.engine.reset();
        }
        self.push_log(&format!("{}타이머 초기화", prefix));
    }

    fn reset_counter_manual(&mut self) {
        let sel = self.selected_station;
        let prefix = self.format_station_prefix(sel);
        let prev = self
            .stations
            .get_mut(&sel)
            .map(|s| s.engine.reset_count())
            .unwrap_or(0);
        if prev > 0 {
            self.push_log(&format!("{}↺ 수동 카운트 초기화 ({} → 0)", prefix, prev));
        } else {
            self.push_log(&format!("{}↺ 수동 카운트 초기화 (0)", prefix));
        }
    }
}

// ── eframe::App impl ──────────────────────────────────────────────────────────

impl eframe::App for App {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        if let Some(os_fs) = ctx.input(|i| i.viewport().fullscreen) {
            self.fullscreen = os_fs;
        }
        if ctx.input(|i| i.key_pressed(egui::Key::F11)) {
            let on = !self.fullscreen;
            self.set_fullscreen(ctx, on);
        } else if self.fullscreen && ctx.input(|i| i.key_pressed(egui::Key::Escape)) {
            self.set_fullscreen(ctx, false);
        }

        self.drain_events();
        self.flush_csv();

        if self.any_timer_running() {
            ctx.request_repaint_after(Duration::from_millis(50));
        } else if self.any_csv_pending() {
            ctx.request_repaint_after(Duration::from_secs(5));
        }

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
            let panel_w = ui.available_width();
            let panel_h = ui.available_height();
            let scale = ((panel_w / 1120.0).min(panel_h / 740.0)).clamp(1.0, 1.8);

            let mut toggle_monitoring = false;
            let mut toggle_dashboard = false;
            let mut toggle_fullscreen = false;
            let btn_label = if self.monitoring { "중지" } else { "모니터링 시작" };
            let dash_label = if self.dashboard { "상세 화면" } else { "전체 현황판" };
            let fs_label = if self.fullscreen {
                "전체화면 해제(F11)"
            } else {
                "전체화면(F11)"
            };

            egui::Frame::group(ui.style()).show(ui, |ui| {
                ui.set_min_width(ui.available_width());
                let row_w = ui.available_width();
                if row_w >= 1060.0 {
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
                            ui.label("국번(예:0, 0-9):");
                            ui.add(
                                egui::TextEdit::singleline(&mut self.station_str)
                                    .desired_width(72.0),
                            );
                            ui.label("주기(ms):");
                            ui.add(
                                egui::TextEdit::singleline(&mut self.poll_ms_str)
                                    .desired_width(50.0),
                            );
                        });
                        if ui.button(btn_label).clicked() {
                            toggle_monitoring = true;
                        }
                        ui.colored_label(self.status_color, &self.status_text);

                        ui.with_layout(
                            egui::Layout::right_to_left(egui::Align::Center),
                            |ui| {
                                if ui.button(fs_label).clicked() {
                                    toggle_fullscreen = true;
                                }
                                if ui.button(dash_label).clicked() {
                                    toggle_dashboard = true;
                                }
                                ui.separator();
                            },
                        );
                    });
                } else {
                    ui.horizontal_wrapped(|ui| {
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
                            ui.label("국번(예:0, 0-9):");
                            ui.add(
                                egui::TextEdit::singleline(&mut self.station_str)
                                    .desired_width(72.0),
                            );
                            ui.label("주기(ms):");
                            ui.add(
                                egui::TextEdit::singleline(&mut self.poll_ms_str)
                                    .desired_width(50.0),
                            );
                        });
                        if ui.button(btn_label).clicked() {
                            toggle_monitoring = true;
                        }
                        ui.colored_label(self.status_color, &self.status_text);
                        ui.separator();
                        if ui.button(dash_label).clicked() {
                            toggle_dashboard = true;
                        }
                        if ui.button(fs_label).clicked() {
                            toggle_fullscreen = true;
                        }
                    });
                }
            });

            if toggle_monitoring {
                if self.monitoring {
                    self.stop_monitoring();
                } else {
                    self.start_monitoring(ctx);
                }
            }
            if toggle_dashboard {
                self.dashboard = !self.dashboard;
            }
            if toggle_fullscreen {
                let on = !self.fullscreen;
                self.set_fullscreen(ctx, on);
            }

            if self.dashboard {
                ui.add_space(6.0);
                self.draw_dashboard(ui);
                return;
            }

            if self.is_multi_station() {
                ui.add_space(4.0);
                egui::Frame::group(ui.style()).show(ui, |ui| {
                    ui.set_min_width(ui.available_width());
                    ui.horizontal_wrapped(|ui| {
                        ui.label("표시 국번:");
                        let station_ids: Vec<(
                            u8,
                            StationLinkState,
                            u64,
                            bool,
                            bool,
                        )> = self
                            .stations
                            .values()
                            .map(|s| (
                                s.station,
                                s.link,
                                s.engine.cut_count(),
                                s.disc_replace_active,
                                s.cut_complete_active,
                            ))
                            .collect();
                        for (st_id, link, cuts, disc_replace, cut_complete) in station_ids {
                            let selected = st_id == self.selected_station;
                            let (dot, suffix, fill, text_color) = if disc_replace {
                                (
                                    "⚠",
                                    " [교체]",
                                    DISC_ALERT_BG,
                                    egui::Color32::WHITE,
                                )
                            } else if cut_complete {
                                (
                                    "✓",
                                    " [완료]",
                                    COMPLETE_ALERT_BG,
                                    COMPLETE_ALERT_TEXT,
                                )
                            } else {
                                let (d, c) = match link {
                                    StationLinkState::Ok => (
                                        "●",
                                        egui::Color32::from_rgb(0x27, 0xAE, 0x60),
                                    ),
                                    StationLinkState::Warn => (
                                        "▲",
                                        egui::Color32::from_rgb(0xE6, 0x7E, 0x22),
                                    ),
                                    StationLinkState::Waiting => (
                                        "○",
                                        egui::Color32::from_rgb(0x88, 0x88, 0x88),
                                    ),
                                };
                                (
                                    d,
                                    "",
                                    if selected {
                                        egui::Color32::from_rgb(0x1F, 0x4E, 0x79)
                                    } else {
                                        egui::Color32::from_rgb(0xF0, 0xF0, 0xF0)
                                    },
                                    if selected { egui::Color32::WHITE } else { c },
                                )
                            };
                            let label = format!("{} {}번 ({}회){}", dot, st_id, cuts, suffix);
                            let text = egui::RichText::new(label).color(text_color);
                            let btn = egui::Button::new(text).fill(fill);
                            if ui.add(btn).clicked() {
                                self.selected_station = st_id;
                            }
                        }
                    });
                });
            }

            ui.add_space(6.0);

            // ── Section 2: 실시간 PLC 입출력 모니터 ────────────────────────
            let is_multi = self.is_multi_station();
            let sel_station = self.selected_station;
            let (snap, d1_value) = match self.stations.get(&sel_station) {
                Some(s) => (s.snapshot, s.d1_value),
                None => (None, None),
            };
            egui::Frame::group(ui.style()).show(ui, |ui| {
                ui.set_min_width(ui.available_width());
                let io_title = if is_multi {
                    format!("실시간 PLC 입출력 모니터 [국번 {:02}] (공장에서 접점 확인용)", sel_station)
                } else {
                    "실시간 PLC 입출력 모니터 (공장에서 접점 확인용)".to_string()
                };
                ui.label(io_title);
                ui.add_space(4.0);

                let row_w = ui.available_width();
                let label_w = (128.0 * scale.min(1.25)).round();
                let item_gap = ui.spacing().item_spacing.x;
                let cell_w = ((row_w - label_w - item_gap * 16.0) / 16.0).max(32.0);
                let cell_h = (cell_w * 0.48).clamp(24.0, 38.0);
                let cell_font = (cell_h * 0.50).clamp(12.0, 18.0);

                let rows = [
                    (
                        "입력 (P000~P00F):",
                        snap.map(|s| s.p0),
                        0x00u32,
                        egui::Color32::from_rgb(0x2E, 0xCC, 0x71),
                    ),
                    (
                        "입력 (P010~P01F):",
                        snap.map(|s| s.p1),
                        0x10u32,
                        egui::Color32::from_rgb(0x2E, 0xCC, 0x71),
                    ),
                    (
                        "출력 (P040~P04F):",
                        snap.map(|s| s.p4),
                        0x40u32,
                        egui::Color32::from_rgb(0xFF, 0x8C, 0x00),
                    ),
                ];

                for (row_label, word_opt, base, on_color) in rows {
                    ui.horizontal(|ui| {
                        ui.allocate_ui_with_layout(
                            egui::vec2(label_w, cell_h),
                            egui::Layout::left_to_right(egui::Align::Center),
                            |ui| {
                                ui.label(row_label);
                            },
                        );
                        for i in 0..16u32 {
                            let on = word_opt.is_some_and(|w| (w >> i) & 1 == 1);
                            let label = format!("{:02X}", base + i);
                            let bg = if on {
                                on_color
                            } else {
                                egui::Color32::from_rgb(0xE0, 0xE0, 0xE0)
                            };
                            let fg = if on {
                                egui::Color32::WHITE
                            } else {
                                egui::Color32::from_rgb(0x33, 0x33, 0x33)
                            };
                            let btn = egui::Button::new(
                                egui::RichText::new(&label).color(fg).size(cell_font),
                            )
                            .fill(bg)
                            .min_size(egui::vec2(cell_w, cell_h));
                            ui.add(btn);
                        }
                    });
                }

                let d1_label = match d1_value {
                    Some(v) => format!("D0001 (공정 스텝): {}", v),
                    None => "D0001 (공정 스텝): -".to_string(),
                };
                ui.label(egui::RichText::new(d1_label).strong());
            });

            ui.add_space(6.0);

            // ── Section 3: 타이머 시작 / 종료 신호 설정 ───────────────────
            let mut trigger_changed = false;
            let mut apply_all_trigger: Option<TriggerConfig> = None;
            let mut updated_trigger: Option<TriggerConfig> = None;

            if let Some(st_state) = self.stations.get_mut(&sel_station) {
                let prev_trigger = st_state.trigger_cfg.clone();
                egui::Frame::group(ui.style()).show(ui, |ui| {
                    ui.set_min_width(ui.available_width());
                    let trig_title = if is_multi {
                        format!(
                            "타이머 시작 / 종료 신호 설정 [국번 {:02} 전용] (호기별로 각각 다르게 저장됩니다)",
                            sel_station
                        )
                    } else {
                        "타이머 시작 / 종료 신호 설정 (확인한 접점을 선택하세요)".to_string()
                    };
                    ui.label(trig_title);
                    ui.add_space(4.0);

                    let draw_start = |ui: &mut egui::Ui, cfg: &mut TriggerConfig| {
                        ui.label("절단 시작 신호:");
                        let start_idx =
                            cfg.start_bit_idx.min(protocol::ALL_BITS.len() - 1);
                        let mut sel = start_idx;
                        egui::ComboBox::from_id_salt(("start_bit", sel_station))
                            .selected_text(protocol::ALL_BITS[start_idx])
                            .show_ui(ui, |ui| {
                                for (i, name) in protocol::ALL_BITS.iter().enumerate() {
                                    ui.selectable_value(&mut sel, i, *name);
                                }
                            });
                        cfg.start_bit_idx = sel;

                        ui.label("  Edge:");
                        let mut start_edge = cfg.start_edge;
                        egui::ComboBox::from_id_salt(("start_edge", sel_station))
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
                        cfg.start_edge = start_edge;
                    };

                    let draw_end = |ui: &mut egui::Ui, cfg: &mut TriggerConfig| {
                        ui.label("절단 종료 신호:");
                        let end_idx = cfg.end_bit_idx.min(protocol::ALL_BITS.len() - 1);
                        let mut sel2 = end_idx;
                        egui::ComboBox::from_id_salt(("end_bit", sel_station))
                            .selected_text(protocol::ALL_BITS[end_idx])
                            .show_ui(ui, |ui| {
                                for (i, name) in protocol::ALL_BITS.iter().enumerate() {
                                    ui.selectable_value(&mut sel2, i, *name);
                                }
                            });
                        cfg.end_bit_idx = sel2;

                        ui.label("  Edge:");
                        let mut end_edge = cfg.end_edge;
                        egui::ComboBox::from_id_salt(("end_edge", sel_station))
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
                        cfg.end_edge = end_edge;
                    };

                    let live_bits = st_state.snapshot.as_ref().map(PlcSnapshot::to_bit_map);

                    // Shared renderer for AND condition groups (disc / complete).
                    let draw_condition_section = |ui: &mut egui::Ui,
                                                  conditions: &mut Vec<SignalCondition>,
                                                  title: &str,
                                                  id_prefix: &str,
                                                  and_color: egui::Color32| {
                        ui.horizontal(|ui| {
                            ui.label(title);
                            if ui.button("+ 조건 추가").clicked() {
                                let next_bit = (0..protocol::ALL_BITS.len())
                                    .find(|i| !conditions.iter().any(|c| c.bit_idx == *i))
                                    .unwrap_or(0);
                                conditions.push(SignalCondition {
                                    bit_idx: next_bit,
                                    active_on: true,
                                });
                            }
                            if conditions.is_empty() {
                                ui.label(
                                    egui::RichText::new("미사용")
                                        .color(egui::Color32::from_rgb(0x88, 0x88, 0x88)),
                                );
                            }
                        });
                        if !conditions.is_empty() {
                            let mut remove_idx: Option<usize> = None;
                            egui::ScrollArea::vertical()
                                .id_salt((id_prefix, sel_station))
                                .max_height(84.0)
                                .show(ui, |ui| {
                                    ui.horizontal_wrapped(|ui| {
                                        for (idx, cond) in conditions.iter_mut().enumerate() {
                                            if idx > 0 {
                                                ui.label(
                                                    egui::RichText::new("AND")
                                                        .strong()
                                                        .color(and_color),
                                                );
                                            }
                                            let matched =
                                                live_bits.as_ref().map(|b| cond.matches(b));
                                            let chip_border = match matched {
                                                Some(true) => {
                                                    egui::Color32::from_rgb(0x27, 0xAE, 0x60)
                                                }
                                                Some(false) => {
                                                    egui::Color32::from_rgb(0xC0, 0xC0, 0xC0)
                                                }
                                                None => {
                                                    egui::Color32::from_rgb(0xD0, 0xD0, 0xD0)
                                                }
                                            };
                                            egui::Frame::none()
                                                .fill(egui::Color32::from_rgb(0xF8, 0xF8, 0xF8))
                                                .stroke(egui::Stroke::new(1.0_f32, chip_border))
                                                .rounding(4.0)
                                                .inner_margin(egui::Margin::symmetric(6.0, 2.0))
                                                .show(ui, |ui| {
                                                    ui.horizontal(|ui| {
                                                        ui.spacing_mut().item_spacing.x = 4.0;
                                                        let (dot, dot_color) = match matched {
                                                            Some(true) => (
                                                                "●",
                                                                egui::Color32::from_rgb(0x27, 0xAE, 0x60),
                                                            ),
                                                            Some(false) => (
                                                                "○",
                                                                egui::Color32::from_rgb(0x88, 0x88, 0x88),
                                                            ),
                                                            None => (
                                                                "○",
                                                                egui::Color32::from_rgb(0xAA, 0xAA, 0xAA),
                                                            ),
                                                        };
                                                        ui.colored_label(dot_color, dot);

                                                        let bit_label =
                                                            cond.bit_name().unwrap_or("?");
                                                        egui::ComboBox::from_id_salt((
                                                            id_prefix,
                                                            sel_station,
                                                            idx,
                                                            "bit",
                                                        ))
                                                        .selected_text(bit_label)
                                                        .width(56.0)
                                                        .show_ui(ui, |ui| {
                                                            for (i, name) in
                                                                protocol::ALL_BITS.iter().enumerate()
                                                            {
                                                                ui.selectable_value(
                                                                    &mut cond.bit_idx,
                                                                    i,
                                                                    *name,
                                                                );
                                                            }
                                                        });

                                                        let active_label = if cond.active_on {
                                                            "ON"
                                                        } else {
                                                            "OFF"
                                                        };
                                                        egui::ComboBox::from_id_salt((
                                                            id_prefix,
                                                            sel_station,
                                                            idx,
                                                            "active",
                                                        ))
                                                        .selected_text(active_label)
                                                        .width(46.0)
                                                        .show_ui(ui, |ui| {
                                                            ui.selectable_value(
                                                                &mut cond.active_on,
                                                                true,
                                                                "ON",
                                                            );
                                                            ui.selectable_value(
                                                                &mut cond.active_on,
                                                                false,
                                                                "OFF",
                                                            );
                                                        });

                                                        if ui.small_button("×").clicked() {
                                                            remove_idx = Some(idx);
                                                        }
                                                    });
                                                });
                                        }
                                    });
                                });
                            if let Some(rm) = remove_idx {
                                conditions.remove(rm);
                            }
                        }
                    };

                    if ui.available_width() >= 860.0 {
                        ui.horizontal(|ui| {
                            draw_start(ui, &mut st_state.trigger_cfg);
                            ui.add_space(24.0);
                            ui.separator();
                            ui.add_space(16.0);
                            draw_end(ui, &mut st_state.trigger_cfg);
                        });
                        ui.horizontal(|ui| {
                            ui.checkbox(
                                &mut st_state.trigger_cfg.auto_enabled,
                                "자동 측정 활성화",
                            );
                            if is_multi {
                                ui.add_space(12.0);
                                if ui.button("현재 신호 설정을 전체 국번에 동일 적용").clicked() {
                                    apply_all_trigger = Some(st_state.trigger_cfg.clone());
                                }
                            }
                        });
                    } else {
                        ui.horizontal(|ui| {
                            draw_start(ui, &mut st_state.trigger_cfg);
                        });
                        ui.horizontal(|ui| {
                            draw_end(ui, &mut st_state.trigger_cfg);
                        });
                        ui.horizontal(|ui| {
                            ui.checkbox(
                                &mut st_state.trigger_cfg.auto_enabled,
                                "자동 측정 활성화",
                            );
                            if is_multi {
                                ui.add_space(12.0);
                                if ui.button("현재 신호 설정을 전체 국번에 동일 적용").clicked() {
                                    apply_all_trigger = Some(st_state.trigger_cfg.clone());
                                }
                            }
                        });
                    }

                    ui.add_space(4.0);
                    draw_condition_section(
                        ui,
                        &mut st_state.trigger_cfg.disc_conditions,
                        "디스크 교체 조건 (모두 만족·AND):",
                        "disc",
                        egui::Color32::from_rgb(0xB7, 0x1C, 0x1C),
                    );
                    ui.add_space(4.0);
                    draw_condition_section(
                        ui,
                        &mut st_state.trigger_cfg.complete_conditions,
                        "절단 완료 조건 (모두 만족·AND):",
                        "complete",
                        COMPLETE_ALERT_FG,
                    );
                    ui.add_space(4.0);
                    draw_condition_section(
                        ui,
                        &mut st_state.trigger_cfg.counter_reset_conditions,
                        "카운터 초기화 조건 (모두 만족·AND):",
                        "counter_reset",
                        egui::Color32::from_rgb(0x15, 0x65, 0xC0),
                    );
                });
                if st_state.trigger_cfg != prev_trigger {
                    trigger_changed = true;
                    updated_trigger = Some(st_state.trigger_cfg.clone());
                    st_state.disc_replace_active =
                        st_state.trigger_cfg.is_disc_replace(st_state.snapshot.as_ref());
                    st_state.cut_complete_active =
                        st_state.trigger_cfg.is_cut_complete(st_state.snapshot.as_ref());
                    st_state.counter_reset_active = if st_state.link == StationLinkState::Ok {
                        st_state
                            .snapshot
                            .as_ref()
                            .map(|s| st_state.trigger_cfg.is_counter_reset(Some(s)))
                    } else {
                        None
                    };
                }
            }

            if let Some(all_cfg) = apply_all_trigger {
                self.saved_config.default_trigger = all_cfg.clone();
                for (&st_id, state) in self.stations.iter_mut() {
                    state.trigger_cfg = all_cfg.clone();
                    state.disc_replace_active =
                        state.trigger_cfg.is_disc_replace(state.snapshot.as_ref());
                    state.cut_complete_active =
                        state.trigger_cfg.is_cut_complete(state.snapshot.as_ref());
                    state.counter_reset_active = if state.link == StationLinkState::Ok {
                        state
                            .snapshot
                            .as_ref()
                            .map(|s| state.trigger_cfg.is_counter_reset(Some(s)))
                    } else {
                        None
                    };
                    self.saved_config.set_trigger_for(st_id, all_cfg.clone());
                }
                self.persist_config();
                self.push_log("신호 설정을 전체 국번에 동일 적용함");
            } else if trigger_changed {
                if let Some(cfg) = updated_trigger {
                    self.saved_config.set_trigger_for(sel_station, cfg);
                }
                self.persist_config();
            }

            ui.add_space(6.0);

            // ── Section 4: 절단 타이머 ────────────────────────────────────
            let (
                phase,
                last_cut_secs,
                live_elapsed_secs,
                link_state,
                disc_replace,
                cut_complete,
                disc_summary,
                complete_summary,
            ) = match self.stations.get(&sel_station) {
                Some(s) => (
                    s.engine.phase(),
                    s.engine.last_cut_secs(),
                    s.engine.current_elapsed_secs(),
                    s.link,
                    s.disc_replace_active,
                    s.cut_complete_active,
                    s.trigger_cfg.disc_conditions_summary(),
                    s.trigger_cfg.complete_conditions_summary(),
                ),
                None => (
                    cutting_timer::timer::TimerPhase::Idle,
                    None,
                    None,
                    StationLinkState::Waiting,
                    false,
                    false,
                    String::new(),
                    String::new(),
                ),
            };
            egui::Frame::group(ui.style()).show(ui, |ui| {
                ui.set_min_width(ui.available_width());
                let btn_scale = scale.min(1.35);
                let timer_font = (40.0 * scale).clamp(38.0, 72.0);
                let phase_font = (14.0 * btn_scale).clamp(13.0, 20.0);
                let live_font = (17.0 * btn_scale).clamp(16.0, 26.0);

                ui.vertical_centered(|ui| {
                    let warn_suffix = if link_state == StationLinkState::Warn {
                        " — ⚠ 응답 없음"
                    } else {
                        ""
                    };
                    let (phase_label, phase_color, main_text, main_color, show_live) =
                        if disc_replace {
                            let sensor_info = if disc_summary.is_empty() {
                                "디스크 교체 필요".to_string()
                            } else {
                                format!("디스크 교체 필요 ({})", disc_summary)
                            };
                            let label = if is_multi {
                                format!("[국번 {:02}] {}{}", sel_station, sensor_info, warn_suffix)
                            } else {
                                format!("{}{}", sensor_info, warn_suffix)
                            };
                            (
                                label,
                                SHORT_CUT_COLOR,
                                "디스크 교체".to_string(),
                                SHORT_CUT_COLOR,
                                false,
                            )
                        } else if cut_complete {
                            let sensor_info = if complete_summary.is_empty() {
                                "소재 전량 절단 완료".to_string()
                            } else {
                                format!("소재 전량 절단 완료 ({})", complete_summary)
                            };
                            let label = if is_multi {
                                format!("[국번 {:02}] {}{}", sel_station, sensor_info, warn_suffix)
                            } else {
                                format!("{}{}", sensor_info, warn_suffix)
                            };
                            (
                                label,
                                COMPLETE_ALERT_FG,
                                "절단 완료".to_string(),
                                COMPLETE_ALERT_FG,
                                false,
                            )
                        } else {
                            let p_color = match phase {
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
                            let p_label = if is_multi {
                                format!(
                                    "[국번 {:02}] 직전 절단 시간 · {}{}",
                                    sel_station,
                                    phase.label(),
                                    warn_suffix
                                )
                            } else {
                                format!("직전 절단 시간 · {}{}", phase.label(), warn_suffix)
                            };
                            let (m_text, m_color) = match last_cut_secs {
                                Some(secs) => {
                                    let c = if cutting_timer::timer::is_short_cut(secs) {
                                        SHORT_CUT_COLOR
                                    } else {
                                        egui::Color32::from_rgb(0x1A, 0x1A, 0x1A)
                                    };
                                    (format!("{:.2} 초", secs), c)
                                }
                                None => (
                                    "- 초".to_string(),
                                    egui::Color32::from_rgb(0x66, 0x66, 0x66),
                                ),
                            };
                            (p_label, p_color, m_text, m_color, true)
                        };

                    ui.label(
                        egui::RichText::new(phase_label)
                            .color(phase_color)
                            .size(phase_font),
                    );

                    ui.label(
                        egui::RichText::new(main_text)
                            .size(timer_font)
                            .strong()
                            .color(main_color),
                    );

                    if show_live {
                        let live_rich = if let Some(live_secs) = live_elapsed_secs {
                            egui::RichText::new(format!("▶ 실시간 절단: {:.2} 초", live_secs))
                                .size(live_font)
                                .strong()
                                .color(egui::Color32::from_rgb(0x0A, 0x7D, 0x2C))
                        } else {
                            egui::RichText::new("실시간 절단: 0.00 초")
                                .size(live_font)
                                .color(egui::Color32::from_rgb(0x66, 0x66, 0x66))
                        };
                        ui.label(live_rich);
                    }

                    let btn_w = (104.0 * btn_scale).round();
                    let btn_h = (28.0 * btn_scale).round();
                    let btn_gap = (12.0 * btn_scale).round();
                    let btn_font = (13.0 * btn_scale).clamp(13.0, 18.0);
                    let total_btn_w = btn_w * 3.0 + btn_gap * 2.0;

                    ui.add_space(4.0);
                    ui.allocate_ui(egui::vec2(total_btn_w, btn_h), |ui| {
                        ui.horizontal(|ui| {
                            ui.spacing_mut().item_spacing.x = btn_gap;
                            if ui
                                .add_sized(
                                    [btn_w, btn_h],
                                    egui::Button::new(
                                        egui::RichText::new("수동 START").size(btn_font),
                                    ),
                                )
                                .clicked()
                            {
                                self.manual_start();
                            }
                            if ui
                                .add_sized(
                                    [btn_w, btn_h],
                                    egui::Button::new(
                                        egui::RichText::new("수동 END").size(btn_font),
                                    ),
                                )
                                .clicked()
                            {
                                self.manual_end();
                            }
                            if ui
                                .add_sized(
                                    [btn_w, btn_h],
                                    egui::Button::new(
                                        egui::RichText::new("초기화").size(btn_font),
                                    ),
                                )
                                .clicked()
                            {
                                self.reset_timer();
                            }
                        });
                    });
                });
            });

            ui.add_space(6.0);

            // ── Section 5: 절단 시간 기록 ──────────────────────────────────
            let rem_for_5_and_6 = ui.available_height();
            let table_height = ((rem_for_5_and_6 - 128.0) * 0.56).clamp(64.0, 420.0);
            let table_scale = scale.min(1.25);
            let row_h = (24.0 * table_scale).round();
            let table_font = (13.0 * table_scale).clamp(12.5, 17.0);

            egui::Frame::group(ui.style()).show(ui, |ui| {
                ui.set_min_width(ui.available_width());
                let cut_count = self
                    .stations
                    .get(&sel_station)
                    .map(|s| s.engine.cut_count())
                    .unwrap_or(0);
                let hist_title = if is_multi {
                    format!(
                        "절단 시간 기록 [국번 {:02}] — 카운트 {}회 ({} 통합 자동 저장)",
                        sel_station, cut_count, self.csv_filename
                    )
                } else {
                    format!(
                        "절단 시간 기록 — 카운트 {}회 ({} 자동 저장)",
                        cut_count, self.csv_filename
                    )
                };
                let mut do_reset_counter = false;
                ui.horizontal_wrapped(|ui| {
                    ui.label(hist_title);
                    ui.add_space(8.0);
                    if ui.small_button("카운트 초기화").clicked() {
                        do_reset_counter = true;
                    }
                });
                if do_reset_counter {
                    self.reset_counter_manual();
                }
                ui.add_space(4.0);

                let col_total = (ui.available_width() - 52.0).max(500.0);
                let col_count = (col_total * 0.12).max(70.0);
                let col_start = (col_total * 0.34).max(160.0);
                let col_end = (col_total * 0.34).max(160.0);
                let col_dur = (col_total * 0.20).max(100.0);

                ui.horizontal(|ui| {
                    ui.add_sized(
                        [col_count, row_h],
                        egui::Label::new(
                            egui::RichText::new("카운트").strong().size(table_font),
                        ),
                    );
                    ui.add_sized(
                        [col_start, row_h],
                        egui::Label::new(
                            egui::RichText::new("시작 시각").strong().size(table_font),
                        ),
                    );
                    ui.add_sized(
                        [col_end, row_h],
                        egui::Label::new(
                            egui::RichText::new("종료 시각").strong().size(table_font),
                        ),
                    );
                    ui.add_sized(
                        [col_dur, row_h],
                        egui::Label::new(
                            egui::RichText::new("절단 시간").strong().size(table_font),
                        ),
                    );
                });
                ui.separator();

                if let Some(st) = self.stations.get(&sel_station) {
                    let history = st.engine.history();
                    egui::ScrollArea::vertical()
                        .id_salt(("history_scroll", sel_station))
                        .max_height(table_height)
                        .auto_shrink([false, false])
                        .show_rows(
                            ui,
                            row_h,
                            history.len(),
                            |ui, row_range| {
                                for idx in row_range {
                                    let row = &history[idx];
                                    ui.horizontal(|ui| {
                                        ui.add_sized(
                                            [col_count, row_h - 2.0],
                                            egui::Label::new(
                                                egui::RichText::new(format!("{}", row.count))
                                                    .size(table_font),
                                            ),
                                        );
                                        ui.add_sized(
                                            [col_start, row_h - 2.0],
                                            egui::Label::new(
                                                egui::RichText::new(&row.start_wall)
                                                    .size(table_font),
                                            ),
                                        );
                                        ui.add_sized(
                                            [col_end, row_h - 2.0],
                                            egui::Label::new(
                                                egui::RichText::new(&row.end_wall)
                                                    .size(table_font),
                                            ),
                                        );
                                        let dur_text = egui::RichText::new(format!(
                                            "{:.2} 초",
                                            row.elapsed_secs
                                        ))
                                        .size(table_font);
                                        let dur_text = if cutting_timer::timer::is_short_cut(
                                            row.elapsed_secs,
                                        ) {
                                            dur_text.color(SHORT_CUT_COLOR).strong()
                                        } else {
                                            dur_text
                                        };
                                        ui.add_sized(
                                            [col_dur, row_h - 2.0],
                                            egui::Label::new(dur_text),
                                        );
                                    });
                                }
                            },
                        );
                }
            });

            ui.add_space(6.0);

            // ── Section 6: 통신 로그 ───────────────────────────────────────
            let sec6_avail = ui.available_height();
            let log_height = (sec6_avail - 46.0).max(96.0);
            let log_font = (12.0 * scale.min(1.25)).clamp(12.0, 15.0);

            egui::Frame::group(ui.style()).show(ui, |ui| {
                ui.set_min_width(ui.available_width());
                ui.label("통신 로그");
                ui.add_space(4.0);

                egui::ScrollArea::vertical()
                    .id_salt("comm_log_scroll")
                    .max_height(log_height)
                    .auto_shrink([false, false])
                    .stick_to_bottom(true)
                    .show(ui, |ui| {
                        ui.set_min_width(ui.available_width());
                        ui.add(
                            egui::Label::new(
                                egui::RichText::new(&self.comm_log_text)
                                    .monospace()
                                    .size(log_font),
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

        if let Some(fam) = fonts
            .families
            .get_mut(&egui::FontFamily::Proportional)
        {
            fam.push("korean".to_owned());
        }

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
        .with_inner_size([1160.0, 780.0])
        .with_min_inner_size([860.0, 660.0])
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