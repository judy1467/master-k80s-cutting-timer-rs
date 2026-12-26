use chrono::Local;
use std::collections::VecDeque;
use std::time::Instant;

// ---------------------------------------------------------------------------
// TriggerEdge
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TriggerEdge {
    OnRising,
    OnFalling,
}

impl TriggerEdge {
    pub fn label(&self) -> &'static str {
        match self {
            TriggerEdge::OnRising => "ON 될 때",
            TriggerEdge::OnFalling => "OFF 될 때",
        }
    }

    pub fn as_config_str(&self) -> &'static str {
        match self {
            TriggerEdge::OnRising => "rising",
            TriggerEdge::OnFalling => "falling",
        }
    }

    pub fn from_config_str(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "rising" | "on" => Some(TriggerEdge::OnRising),
            "falling" | "off" => Some(TriggerEdge::OnFalling),
            _ => None,
        }
    }

    pub fn matches(&self, prev: bool, curr: bool) -> bool {
        match self {
            TriggerEdge::OnRising => !prev && curr,
            TriggerEdge::OnFalling => prev && !curr,
        }
    }

    /// Return `true` if `curr` is already in the post-trigger level for this edge.
    pub fn is_at_target_level(&self, curr: bool) -> bool {
        match self {
            TriggerEdge::OnRising => curr,
            TriggerEdge::OnFalling => !curr,
        }
    }
}

// ---------------------------------------------------------------------------
// TimerPhase
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TimerPhase {
    Idle,
    Running,
    Completed,
}

impl TimerPhase {
    pub fn label(&self) -> &'static str {
        match self {
            TimerPhase::Idle => "대기 중",
            TimerPhase::Running => "절단 진행 중...",
            TimerPhase::Completed => "절단 완료",
        }
    }
}

// ---------------------------------------------------------------------------
// CutRecord
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct CutRecord {
    pub count: u64,
    pub start_wall: String,
    pub end_wall: String,
    pub elapsed_secs: f64,
}

// ---------------------------------------------------------------------------
// SignalCondition
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SignalCondition {
    /// Contact index in `crate::protocol::ALL_BITS`.
    pub bit_idx: usize,
    /// `true` when this condition matches while the contact is ON.
    pub active_on: bool,
}

pub type DiscCondition = SignalCondition;

impl SignalCondition {
    pub fn bit_name(&self) -> Option<&'static str> {
        crate::protocol::ALL_BITS.get(self.bit_idx).copied()
    }

    pub fn matches(&self, bit_map: &[bool; 48]) -> bool {
        if self.bit_idx >= bit_map.len() {
            return false;
        }
        bit_map[self.bit_idx] == self.active_on
    }

    pub fn format_label(&self) -> String {
        let name = self.bit_name().unwrap_or("?");
        let state = if self.active_on { "ON" } else { "OFF" };
        format!("{}={}", name, state)
    }
}

// ---------------------------------------------------------------------------
// TriggerConfig
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TriggerConfig {
    pub auto_enabled: bool,
    pub start_bit_idx: usize,
    pub start_edge: TriggerEdge,
    pub end_bit_idx: usize,
    pub end_edge: TriggerEdge,
    /// All conditions must match (logical AND) to trigger "디스크 교체".
    /// Empty means disabled.
    pub disc_conditions: Vec<DiscCondition>,
    /// All conditions must match (logical AND) to signal "소재 전량 절단 완료".
    /// Empty means disabled.
    pub complete_conditions: Vec<SignalCondition>,
    /// All conditions must match (logical AND) to reset the cut counter to 0
    /// on a rising transition (false -> true). Empty means disabled.
    pub counter_reset_conditions: Vec<SignalCondition>,
}

impl Default for TriggerConfig {
    fn default() -> Self {
        Self {
            auto_enabled: true,
            start_bit_idx: 32,
            start_edge: TriggerEdge::OnRising,
            end_bit_idx: 32,
            end_edge: TriggerEdge::OnFalling,
            disc_conditions: Vec::new(),
            complete_conditions: Vec::new(),
            counter_reset_conditions: Vec::new(),
        }
    }
}

impl TriggerConfig {
    fn eval_conditions_bits(conditions: &[SignalCondition], bit_map: &[bool; 48]) -> bool {
        !conditions.is_empty() && conditions.iter().all(|c| c.matches(bit_map))
    }

    fn eval_conditions(
        conditions: &[SignalCondition],
        snapshot: Option<&crate::protocol::PlcSnapshot>,
    ) -> bool {
        let Some(snap) = snapshot else {
            return false;
        };
        Self::eval_conditions_bits(conditions, &snap.to_bit_map())
    }

    fn summarize_conditions(conditions: &[SignalCondition]) -> String {
        conditions
            .iter()
            .map(SignalCondition::format_label)
            .collect::<Vec<_>>()
            .join(" & ")
    }

    pub fn is_disc_replace(&self, snapshot: Option<&crate::protocol::PlcSnapshot>) -> bool {
        Self::eval_conditions(&self.disc_conditions, snapshot)
    }

    pub fn is_disc_replace_bits(&self, bit_map: &[bool; 48]) -> bool {
        Self::eval_conditions_bits(&self.disc_conditions, bit_map)
    }

    pub fn disc_conditions_summary(&self) -> String {
        Self::summarize_conditions(&self.disc_conditions)
    }

    pub fn is_cut_complete(&self, snapshot: Option<&crate::protocol::PlcSnapshot>) -> bool {
        Self::eval_conditions(&self.complete_conditions, snapshot)
    }

    pub fn complete_conditions_summary(&self) -> String {
        Self::summarize_conditions(&self.complete_conditions)
    }

    pub fn is_counter_reset(&self, snapshot: Option<&crate::protocol::PlcSnapshot>) -> bool {
        Self::eval_conditions(&self.counter_reset_conditions, snapshot)
    }

    pub fn counter_reset_conditions_summary(&self) -> String {
        Self::summarize_conditions(&self.counter_reset_conditions)
    }
}

// ---------------------------------------------------------------------------
// Constants
// ---------------------------------------------------------------------------

pub const MAX_HISTORY_ROWS: usize = 500;
/// Cuts shorter than this threshold (seconds) are highlighted in red.
pub const SHORT_CUT_THRESHOLD_SECS: f64 = 60.0;

pub fn is_short_cut(elapsed_secs: f64) -> bool {
    elapsed_secs < SHORT_CUT_THRESHOLD_SECS
}

// ---------------------------------------------------------------------------
// TriggerOutcome
// ---------------------------------------------------------------------------

pub enum TriggerOutcome {
    None,
    Started(String),
    Stopped(CutRecord, String),
    Aborted(String),
}

// ---------------------------------------------------------------------------
// CuttingTimerEngine
// ---------------------------------------------------------------------------

pub struct CuttingTimerEngine {
    phase: TimerPhase,
    start_instant: Option<Instant>,
    start_wall: String,
    last_elapsed_secs: f64,
    cut_count: u64,
    history: VecDeque<CutRecord>,
    prev_bits: Option<[bool; 48]>,
    started_by_auto: bool,
}

impl CuttingTimerEngine {
    pub fn new(initial_cut_count: u64) -> Self {
        Self {
            phase: TimerPhase::Idle,
            start_instant: None,
            start_wall: String::new(),
            last_elapsed_secs: 0.0,
            cut_count: initial_cut_count,
            history: VecDeque::new(),
            prev_bits: None,
            started_by_auto: false,
        }
    }

    /// Called on connect / disconnect / reconnect so that edges spanning a
    /// reconnection never fire spuriously.
    pub fn clear_prev_bits(&mut self) {
        self.prev_bits = None;
    }

    /// Cancel an in-flight automatic measurement when PLC monitoring drops or
    /// stops mid-cut so a missed end edge cannot stall the timer or merge two
    /// cycles into one bogus CSV record. Manual stopwatch runs are preserved.
    pub fn abort_auto_if_running(&mut self, reason: &str) -> Option<String> {
        self.prev_bits = None;
        if self.phase == TimerPhase::Running && self.started_by_auto {
            self.phase = TimerPhase::Idle;
            self.start_instant = None;
            self.last_elapsed_secs = 0.0;
            self.started_by_auto = false;
            Some(format!("⚠ {} — 진행 중이던 자동 측정 취소됨", reason))
        } else {
            None
        }
    }

    pub fn phase(&self) -> TimerPhase {
        self.phase
    }

    pub fn cut_count(&self) -> u64 {
        self.cut_count
    }

    pub fn is_running(&self) -> bool {
        self.phase == TimerPhase::Running
    }

    pub fn display_elapsed_secs(&self) -> f64 {
        if self.phase == TimerPhase::Running {
            self.start_instant
                .map(|t| t.elapsed().as_secs_f64())
                .unwrap_or(0.0)
        } else {
            self.last_elapsed_secs
        }
    }

    /// Most recent completed cut record (including one seeded from CSV).
    pub fn last_cut(&self) -> Option<&CutRecord> {
        self.history.front()
    }

    /// Duration in seconds of the most recent completed cut, if any.
    pub fn last_cut_secs(&self) -> Option<f64> {
        self.history.front().map(|r| r.elapsed_secs)
    }

    /// Live elapsed seconds while a cut is actively running, or `None` otherwise.
    pub fn current_elapsed_secs(&self) -> Option<f64> {
        if self.phase == TimerPhase::Running {
            Some(
                self.start_instant
                    .map(|t| t.elapsed().as_secs_f64())
                    .unwrap_or(0.0),
            )
        } else {
            None
        }
    }

    pub fn history(&self) -> &VecDeque<CutRecord> {
        &self.history
    }

    /// Seed the most recent record loaded from the CSV log at startup so the
    /// dashboard can show the last cut time before a new cut completes.
    pub fn seed_last_record(&mut self, rec: CutRecord) {
        if self.history.is_empty() {
            if self.phase == TimerPhase::Idle {
                self.last_elapsed_secs = rec.elapsed_secs;
                self.phase = TimerPhase::Completed;
            }
            self.history.push_front(rec);
        }
    }

    fn start_internal(&mut self, is_auto: bool) -> Option<String> {
        if self.phase == TimerPhase::Running {
            return None;
        }
        self.start_instant = Some(Instant::now());
        self.start_wall = Local::now().format("%Y-%m-%d %H:%M:%S").to_string();
        self.phase = TimerPhase::Running;
        self.started_by_auto = is_auto;
        Some("▶ 타이머 시작".into())
    }

    /// Start the timer manually.  Returns `None` when already running.
    pub fn start_manual(&mut self) -> Option<String> {
        self.start_internal(false)
    }

    fn stop_internal(&mut self, increment_count: bool) -> Option<(CutRecord, String)> {
        if self.phase != TimerPhase::Running {
            return None;
        }
        let elapsed = self
            .start_instant
            .map(|t| t.elapsed().as_secs_f64())
            .unwrap_or(0.0);
        let end_wall = Local::now().format("%Y-%m-%d %H:%M:%S").to_string();

        if increment_count {
            self.cut_count += 1;
        }
        self.last_elapsed_secs = elapsed;
        self.phase = TimerPhase::Completed;
        self.started_by_auto = false;

        let record = CutRecord {
            count: self.cut_count,
            start_wall: self.start_wall.clone(),
            end_wall,
            elapsed_secs: elapsed,
        };

        self.history.push_front(record.clone());
        if self.history.len() > MAX_HISTORY_ROWS {
            self.history.truncate(MAX_HISTORY_ROWS);
        }

        let msg = if increment_count {
            format!("■ 타이머 종료: {:.2} 초", elapsed)
        } else {
            format!(
                "■ 타이머 종료: {:.2} 초 (디스크 교체 동시 감지 — 카운트 {} 유지)",
                elapsed, self.cut_count
            )
        };
        Some((record, msg))
    }

    /// Stop the timer manually.  Returns `None` when not running.
    pub fn stop_manual(&mut self) -> Option<(CutRecord, String)> {
        self.stop_internal(true)
    }

    /// Reset the phase back to Idle.  Does **not** clear history or cut_count.
    pub fn reset(&mut self) {
        if self.phase == TimerPhase::Running {
            self.prev_bits = None;
        }
        self.phase = TimerPhase::Idle;
        self.start_instant = None;
        self.last_elapsed_secs = 0.0;
        self.started_by_auto = false;
    }

    /// Reset the cut counter back to 0 (e.g. when the machine's counter reset
    /// button is pressed for a new batch). Returns the previous count and
    /// preserves active timing and cut history.
    pub fn reset_count(&mut self) -> u64 {
        let prev = self.cut_count;
        self.cut_count = 0;
        prev
    }

    /// Feed the latest 48-bit snapshot and evaluate auto-trigger edges.
    pub fn process_bits(
        &mut self,
        curr_bits: [bool; 48],
        cfg: &TriggerConfig,
    ) -> TriggerOutcome {
        let start_idx = cfg.start_bit_idx.min(47);
        let end_idx = cfg.end_bit_idx.min(47);
        let mut outcome = TriggerOutcome::None;

        if cfg.auto_enabled {
            if let Some(prev) = self.prev_bits {
                if self.phase != TimerPhase::Running {
                    // Check start edge
                    if cfg.start_edge.matches(prev[start_idx], curr_bits[start_idx]) {
                        if let Some(msg) = self.start_internal(true) {
                            outcome = TriggerOutcome::Started(msg);
                        }
                    }
                } else if self.started_by_auto {
                    // Only auto-started runs are terminated by the PLC end edge;
                    // manual stopwatch runs end only via stop_manual() / reset().
                    if cfg.end_edge.matches(prev[end_idx], curr_bits[end_idx]) {
                        let disc_active = cfg.is_disc_replace_bits(&curr_bits);
                        if let Some((record, msg)) = self.stop_internal(!disc_active) {
                            outcome = TriggerOutcome::Stopped(record, msg);
                        }
                    }
                }
            } else if self.phase == TimerPhase::Running
                && self.started_by_auto
                && cfg.end_edge.is_at_target_level(curr_bits[end_idx])
            {
                // Reconnected after a gap while an auto-cut was running, and the
                // end contact is already in its finished state: cancel rather than
                // letting the timer stall into the next cycle.
                if let Some(msg) = self.abort_auto_if_running("재연결 시 이미 종료 접점 복귀 상태") {
                    outcome = TriggerOutcome::Aborted(msg);
                }
            }
        }

        self.prev_bits = Some(curr_bits);
        outcome
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    /// Helper: build a 48-bit array with only `idx` set to `val`.
    fn bits_with(idx: usize, val: bool) -> [bool; 48] {
        let mut b = [false; 48];
        b[idx] = val;
        b
    }

    // -----------------------------------------------------------------------
    // First poll never triggers even if start bit is already ON
    // -----------------------------------------------------------------------
    #[test]
    fn first_poll_never_triggers() {
        let mut engine = CuttingTimerEngine::new(0);
        let cfg = TriggerConfig::default();

        // First poll: start bit (32) is already ON — should NOT trigger
        // because prev_bits is None.
        let outcome = engine.process_bits(bits_with(32, true), &cfg);
        assert!(
            matches!(outcome, TriggerOutcome::None),
            "first poll must not fire"
        );
        assert_eq!(engine.phase(), TimerPhase::Idle);
    }

    // -----------------------------------------------------------------------
    // Rising edge starts, falling edge stops and records CutRecord
    // -----------------------------------------------------------------------
    #[test]
    fn rising_starts_falling_stops() {
        let mut engine = CuttingTimerEngine::new(0);
        let cfg = TriggerConfig::default();

        // Poll 1: bit 32 = false (seed prev_bits)
        engine.process_bits(bits_with(32, false), &cfg);
        assert_eq!(engine.phase(), TimerPhase::Idle);

        // Poll 2: bit 32 goes true → rising edge → start
        let outcome = engine.process_bits(bits_with(32, true), &cfg);
        assert!(
            matches!(outcome, TriggerOutcome::Started(_)),
            "rising edge should start"
        );
        assert_eq!(engine.phase(), TimerPhase::Running);

        // Poll 3: bit 32 goes false → falling edge → stop
        let outcome = engine.process_bits(bits_with(32, false), &cfg);
        assert!(
            matches!(outcome, TriggerOutcome::Stopped(_, _)),
            "falling edge should stop"
        );
        assert_eq!(engine.phase(), TimerPhase::Completed);

        // Verify the recorded cut
        let hist = engine.history();
        assert_eq!(hist.len(), 1);
        let rec = &hist[0];
        assert_eq!(rec.count, 1);
        assert!(!rec.start_wall.is_empty());
        assert!(!rec.end_wall.is_empty());
        assert!(rec.elapsed_secs >= 0.0);
    }

    // -----------------------------------------------------------------------
    // Reconnect (clear_prev_bits) prevents false edge trigger
    // -----------------------------------------------------------------------
    #[test]
    fn reconnect_prevents_false_trigger() {
        let mut engine = CuttingTimerEngine::new(0);
        let cfg = TriggerConfig::default();

        // Poll 1: bit 32 = false
        engine.process_bits(bits_with(32, false), &cfg);

        // Simulate reconnect — prev_bits cleared
        engine.clear_prev_bits();

        // Poll 2: bit 32 = true (looks like rising edge but prev is gone)
        let outcome = engine.process_bits(bits_with(32, true), &cfg);
        assert!(
            matches!(outcome, TriggerOutcome::None),
            "after clear_prev_bits the rising edge must not fire"
        );
        assert_eq!(engine.phase(), TimerPhase::Idle);
    }

    // -----------------------------------------------------------------------
    // reset() does not clear history or cut_count
    // -----------------------------------------------------------------------
    #[test]
    fn reset_preserves_history_and_count() {
        let mut engine = CuttingTimerEngine::new(5);
        let cfg = TriggerConfig::default();

        // Seed prev_bits
        engine.process_bits(bits_with(32, false), &cfg);
        // Rising → start
        engine.process_bits(bits_with(32, true), &cfg);
        // Falling → stop
        engine.process_bits(bits_with(32, false), &cfg);

        assert_eq!(engine.phase(), TimerPhase::Completed);
        assert_eq!(engine.history().len(), 1);

        // Reset
        engine.reset();
        assert_eq!(engine.phase(), TimerPhase::Idle);
        assert_eq!(engine.history().len(), 1, "history must survive reset");
        assert_eq!(
            engine.history()[0].count, 6,
            "cut_count (5 initial + 1) must survive reset"
        );
    }

    // -----------------------------------------------------------------------
    // History capped at MAX_HISTORY_ROWS
    // -----------------------------------------------------------------------
    #[test]
    fn history_capped_at_max() {
        let mut engine = CuttingTimerEngine::new(0);
        let cfg = TriggerConfig::default();

        // Seed prev_bits with bit 32 = false
        engine.process_bits(bits_with(32, false), &cfg);

        // Run enough cycles to exceed MAX_HISTORY_ROWS
        let total_cycles = MAX_HISTORY_ROWS + 50;
        for i in 0..total_cycles {
            let on = i % 2 == 0; // alternate true / false
            engine.process_bits(bits_with(32, on), &cfg);
        }

        assert!(
            engine.history().len() <= MAX_HISTORY_ROWS,
            "history length {} must be <= {}",
            engine.history().len(),
            MAX_HISTORY_ROWS,
        );
    }

    // -----------------------------------------------------------------------
    // TriggerEdge::label
    // -----------------------------------------------------------------------
    #[test]
    fn edge_labels() {
        assert_eq!(TriggerEdge::OnRising.label(), "ON 될 때");
        assert_eq!(TriggerEdge::OnFalling.label(), "OFF 될 때");
    }

    // -----------------------------------------------------------------------
    // TimerPhase::label
    // -----------------------------------------------------------------------
    #[test]
    fn phase_labels() {
        assert_eq!(TimerPhase::Idle.label(), "대기 중");
        assert_eq!(TimerPhase::Running.label(), "절단 진행 중...");
        assert_eq!(TimerPhase::Completed.label(), "절단 완료");
    }

    // -----------------------------------------------------------------------
    // TriggerEdge::matches
    // -----------------------------------------------------------------------
    #[test]
    fn edge_matches() {
        assert!(TriggerEdge::OnRising.matches(false, true));
        assert!(!TriggerEdge::OnRising.matches(true, true));
        assert!(!TriggerEdge::OnRising.matches(false, false));
        assert!(!TriggerEdge::OnRising.matches(true, false));

        assert!(TriggerEdge::OnFalling.matches(true, false));
        assert!(!TriggerEdge::OnFalling.matches(false, false));
        assert!(!TriggerEdge::OnFalling.matches(true, true));
        assert!(!TriggerEdge::OnFalling.matches(false, true));
    }

    // -----------------------------------------------------------------------
    // display_elapsed_secs while running
    // -----------------------------------------------------------------------
    #[test]
    fn display_elapsed_while_running() {
        let mut engine = CuttingTimerEngine::new(0);
        assert_eq!(engine.display_elapsed_secs(), 0.0);

        engine.start_manual();
        let e = engine.display_elapsed_secs();
        assert!(e >= 0.0, "elapsed should be non-negative while running");
    }

    // -----------------------------------------------------------------------
    // start_manual returns None when already running
    // -----------------------------------------------------------------------
    #[test]
    fn double_start_returns_none() {
        let mut engine = CuttingTimerEngine::new(0);
        assert!(engine.start_manual().is_some());
        assert!(engine.start_manual().is_none());
    }

    // -----------------------------------------------------------------------
    // stop_manual returns None when idle
    // -----------------------------------------------------------------------
    #[test]
    fn stop_when_idle_returns_none() {
        let mut engine = CuttingTimerEngine::new(0);
        assert!(engine.stop_manual().is_none());
    }

    #[test]
    fn disconnect_during_auto_cut_aborts_without_corrupting_count() {
        let mut engine = CuttingTimerEngine::new(10);
        let cfg = TriggerConfig::default();

        // Start an automatic cut on rising edge of bit 32
        engine.process_bits(bits_with(32, false), &cfg);
        assert!(matches!(
            engine.process_bits(bits_with(32, true), &cfg),
            TriggerOutcome::Started(_)
        ));
        assert_eq!(engine.phase(), TimerPhase::Running);

        // Connection drops mid-cut
        let abort_msg = engine.abort_auto_if_running("통신 끊김");
        assert!(abort_msg.is_some());
        assert_eq!(engine.phase(), TimerPhase::Idle);
        assert_eq!(engine.cut_count(), 10);
        assert!(engine.history().is_empty());

        // Manual run should NOT be aborted by abort_auto_if_running
        engine.start_manual();
        assert!(engine.abort_auto_if_running("통신 끊김").is_none());
        assert_eq!(engine.phase(), TimerPhase::Running);
    }

    #[test]
    fn clear_prev_bits_mid_auto_cut_aborts_if_end_already_reached() {
        let mut engine = CuttingTimerEngine::new(0);
        let cfg = TriggerConfig::default();

        engine.process_bits(bits_with(32, false), &cfg);
        engine.process_bits(bits_with(32, true), &cfg);
        assert_eq!(engine.phase(), TimerPhase::Running);

        // Simulate reconnect where only clear_prev_bits() was called,
        // and machine already returned bit 32 to OFF while offline.
        engine.clear_prev_bits();
        let outcome = engine.process_bits(bits_with(32, false), &cfg);
        assert!(matches!(outcome, TriggerOutcome::Aborted(_)));
        assert_eq!(engine.phase(), TimerPhase::Idle);
        assert!(engine.history().is_empty());
    }

    #[test]
    fn disc_replace_and_short_cut_helpers() {
        let mut cfg = TriggerConfig::default();
        let snap_none = crate::protocol::PlcSnapshot {
            p0: 0,
            p1: 0,
            p4: 0,
            d1: 0,
        };
        let snap_p5_only = crate::protocol::PlcSnapshot {
            p0: 1 << 5, // P005 ON, P006 OFF
            p1: 0,
            p4: 0,
            d1: 0,
        };
        let snap_p5_p6 = crate::protocol::PlcSnapshot {
            p0: (1 << 5) | (1 << 6), // P005 ON, P006 ON
            p1: 0,
            p4: 0,
            d1: 0,
        };
        let snap_p5_p6_p7 = crate::protocol::PlcSnapshot {
            p0: (1 << 5) | (1 << 6) | (1 << 7),
            p1: 0,
            p4: 0,
            d1: 0,
        };

        // Disabled by default (empty condition list)
        assert!(!cfg.is_disc_replace(Some(&snap_p5_p6)));
        assert!(!cfg.is_disc_replace(None));

        // Single condition: P005=ON
        cfg.disc_conditions.push(DiscCondition {
            bit_idx: 5,
            active_on: true,
        });
        assert!(!cfg.is_disc_replace(None));
        assert!(cfg.is_disc_replace(Some(&snap_p5_only)));
        assert!(!cfg.is_disc_replace(Some(&snap_none)));
        assert_eq!(cfg.disc_conditions_summary(), "P005=ON");

        // Two AND conditions: P005=ON & P006=ON
        cfg.disc_conditions.push(DiscCondition {
            bit_idx: 6,
            active_on: true,
        });
        assert!(!cfg.is_disc_replace(Some(&snap_p5_only)));
        assert!(cfg.is_disc_replace(Some(&snap_p5_p6)));
        assert_eq!(cfg.disc_conditions_summary(), "P005=ON & P006=ON");

        // Three AND conditions including active-low: P005=ON & P006=ON & P007=OFF
        cfg.disc_conditions.push(DiscCondition {
            bit_idx: 7,
            active_on: false,
        });
        assert!(cfg.is_disc_replace(Some(&snap_p5_p6)));
        assert!(!cfg.is_disc_replace(Some(&snap_p5_p6_p7)));
        assert_eq!(
            cfg.disc_conditions_summary(),
            "P005=ON & P006=ON & P007=OFF"
        );

        // Short-cut threshold
        assert!(is_short_cut(0.0));
        assert!(is_short_cut(59.99));
        assert!(!is_short_cut(60.0));
        assert!(!is_short_cut(75.5));
    }

    #[test]
    fn cut_complete_conditions() {
        let mut cfg = TriggerConfig::default();
        let snap_none = crate::protocol::PlcSnapshot {
            p0: 0,
            p1: 0,
            p4: 0,
            d1: 0,
        };
        let snap_p5_only = crate::protocol::PlcSnapshot {
            p0: 1 << 5,
            p1: 0,
            p4: 0,
            d1: 0,
        };
        let snap_p5_p6 = crate::protocol::PlcSnapshot {
            p0: (1 << 5) | (1 << 6),
            p1: 0,
            p4: 0,
            d1: 0,
        };
        let snap_p5_p6_p7 = crate::protocol::PlcSnapshot {
            p0: (1 << 5) | (1 << 6) | (1 << 7),
            p1: 0,
            p4: 0,
            d1: 0,
        };

        // Disabled by default (empty condition list)
        assert!(!cfg.is_cut_complete(Some(&snap_p5_p6)));
        assert!(!cfg.is_cut_complete(None));
        assert_eq!(cfg.complete_conditions_summary(), "");

        // Single condition: P005=ON
        cfg.complete_conditions.push(SignalCondition {
            bit_idx: 5,
            active_on: true,
        });
        assert!(!cfg.is_cut_complete(None));
        assert!(cfg.is_cut_complete(Some(&snap_p5_only)));
        assert!(!cfg.is_cut_complete(Some(&snap_none)));
        assert_eq!(cfg.complete_conditions_summary(), "P005=ON");

        // Two AND conditions: P005=ON & P006=ON
        cfg.complete_conditions.push(SignalCondition {
            bit_idx: 6,
            active_on: true,
        });
        assert!(!cfg.is_cut_complete(Some(&snap_p5_only)));
        assert!(cfg.is_cut_complete(Some(&snap_p5_p6)));
        assert_eq!(
            cfg.complete_conditions_summary(),
            "P005=ON & P006=ON"
        );

        // Three AND conditions including active-low: P005=ON & P006=ON & P007=OFF
        cfg.complete_conditions.push(SignalCondition {
            bit_idx: 7,
            active_on: false,
        });
        assert!(cfg.is_cut_complete(Some(&snap_p5_p6)));
        assert!(!cfg.is_cut_complete(Some(&snap_p5_p6_p7)));
        assert_eq!(
            cfg.complete_conditions_summary(),
            "P005=ON & P006=ON & P007=OFF"
        );
    }

    #[test]
    fn manual_run_ignores_auto_end_edge() {
        let mut engine = CuttingTimerEngine::new(0);
        let cfg = TriggerConfig::default();

        // Seed prev_bits with bit 32 ON
        engine.process_bits(bits_with(32, true), &cfg);
        assert!(engine.start_manual().is_some());
        assert_eq!(engine.phase(), TimerPhase::Running);

        // Falling edge on PLC end bit must NOT stop the manual run
        let outcome = engine.process_bits(bits_with(32, false), &cfg);
        assert!(matches!(outcome, TriggerOutcome::None));
        assert_eq!(engine.phase(), TimerPhase::Running);
        assert_eq!(engine.cut_count(), 0);
        assert!(engine.history().is_empty());

        // Manual stop still works normally
        assert!(engine.stop_manual().is_some());
        assert_eq!(engine.phase(), TimerPhase::Completed);
        assert_eq!(engine.cut_count(), 1);
    }

    #[test]
    fn reset_while_running_clears_prev_bits() {
        let mut engine = CuttingTimerEngine::new(0);
        let cfg = TriggerConfig {
            auto_enabled: true,
            start_bit_idx: 32,
            start_edge: TriggerEdge::OnFalling,
            end_bit_idx: 32,
            end_edge: TriggerEdge::OnRising,
            disc_conditions: Vec::new(),
            complete_conditions: Vec::new(),
            counter_reset_conditions: Vec::new(),
        };

        // Start manual run while bit 32 is ON, then reset mid-run
        engine.process_bits(bits_with(32, true), &cfg);
        engine.start_manual();
        engine.reset();
        assert_eq!(engine.phase(), TimerPhase::Idle);

        // Next poll with bit 32 OFF must NOT immediately trigger a falling-edge start
        let outcome = engine.process_bits(bits_with(32, false), &cfg);
        assert!(matches!(outcome, TriggerOutcome::None));
        assert_eq!(engine.phase(), TimerPhase::Idle);
    }

    #[test]
    fn seed_last_record_updates_display_elapsed_and_phase() {
        let mut engine = CuttingTimerEngine::new(5);
        engine.seed_last_record(CutRecord {
            count: 5,
            start_wall: "2026-12-21 10:00:00".into(),
            end_wall: "2026-12-21 10:01:12".into(),
            elapsed_secs: 72.34,
        });
        assert_eq!(engine.phase(), TimerPhase::Completed);
        assert!((engine.display_elapsed_secs() - 72.34).abs() < 1e-6);
        assert_eq!(engine.history().len(), 1);
    }

    #[test]
    fn last_cut_and_current_elapsed_track_independently() {
        let mut engine = CuttingTimerEngine::new(0);
        assert_eq!(engine.last_cut_secs(), None);
        assert_eq!(engine.current_elapsed_secs(), None);

        // Seed previous cut from CSV
        engine.seed_last_record(CutRecord {
            count: 1,
            start_wall: "2026-12-21 10:00:00".into(),
            end_wall: "2026-12-21 10:01:12".into(),
            elapsed_secs: 72.34,
        });
        assert!((engine.last_cut_secs().unwrap() - 72.34).abs() < 1e-6);
        assert_eq!(engine.current_elapsed_secs(), None);

        // While a new cut is running, last_cut_secs remains the previous cut
        // and current_elapsed_secs tracks the live cut.
        engine.start_manual();
        assert!((engine.last_cut_secs().unwrap() - 72.34).abs() < 1e-6);
        assert!(engine.current_elapsed_secs().is_some());

        // Resetting clears live elapsed without losing the previous cut record.
        engine.reset();
        assert!((engine.last_cut_secs().unwrap() - 72.34).abs() < 1e-6);
        assert_eq!(engine.current_elapsed_secs(), None);

        // Completing a new cut updates last_cut_secs and stops live elapsed.
        engine.start_manual();
        let (rec, _) = engine.stop_manual().expect("stop_manual should yield a record");
        assert!((engine.last_cut_secs().unwrap() - rec.elapsed_secs).abs() < 1e-6);
        assert_eq!(engine.current_elapsed_secs(), None);
    }

    #[test]
    fn counter_reset_conditions_and_reset_count() {
        let mut cfg = TriggerConfig::default();
        let snap_off = crate::protocol::PlcSnapshot {
            p0: 0x0000,
            p1: 0x0000,
            p4: 0x0000,
            d1: 0,
        };
        assert!(!cfg.is_counter_reset(Some(&snap_off)));
        assert_eq!(cfg.counter_reset_conditions_summary(), "");

        cfg.counter_reset_conditions = vec![SignalCondition {
            bit_idx: 3, // P003
            active_on: true,
        }];
        assert_eq!(cfg.counter_reset_conditions_summary(), "P003=ON");
        assert!(!cfg.is_counter_reset(Some(&snap_off)));

        let snap_on = crate::protocol::PlcSnapshot {
            p0: 1 << 3,
            p1: 0x0000,
            p4: 0x0000,
            d1: 0,
        };
        assert!(cfg.is_counter_reset(Some(&snap_on)));

        let mut engine = CuttingTimerEngine::new(10);
        engine.seed_last_record(CutRecord {
            count: 10,
            start_wall: "2026-12-27 00:10:00".into(),
            end_wall: "2026-12-27 00:11:00".into(),
            elapsed_secs: 60.0,
        });
        assert_eq!(engine.reset_count(), 10);
        assert_eq!(engine.cut_count(), 0);
        // History and last cut duration are preserved across counter reset.
        assert_eq!(engine.history().len(), 1);
        assert!((engine.last_cut_secs().unwrap() - 60.0).abs() < 1e-6);

        // Next completed cut starts from count 1.
        engine.start_manual();
        let (rec, _) = engine.stop_manual().expect("stop_manual should record");
        assert_eq!(rec.count, 1);
        assert_eq!(engine.cut_count(), 1);
    }

    #[test]
    fn cut_end_with_disc_replace_records_time_without_incrementing_count() {
        let mut engine = CuttingTimerEngine::new(5);
        // Start on P040 rising, end on P040 falling; disc replace when P005=ON & P040=OFF
        let cfg = TriggerConfig {
            auto_enabled: true,
            start_bit_idx: 32, // P040
            start_edge: TriggerEdge::OnRising,
            end_bit_idx: 32, // P040
            end_edge: TriggerEdge::OnFalling,
            disc_conditions: vec![
                SignalCondition {
                    bit_idx: 5, // P005
                    active_on: true,
                },
                SignalCondition {
                    bit_idx: 32, // P040
                    active_on: false,
                },
            ],
            complete_conditions: Vec::new(),
            counter_reset_conditions: Vec::new(),
        };

        // Seed prev_bits: all OFF
        assert!(matches!(
            engine.process_bits([false; 48], &cfg),
            TriggerOutcome::None
        ));

        // Cut starts: P040 rises
        assert!(matches!(
            engine.process_bits(bits_with(32, true), &cfg),
            TriggerOutcome::Started(_)
        ));
        assert_eq!(engine.phase(), TimerPhase::Running);

        // Disc sensor trips while still cutting (P005=ON, P040=ON)
        let mut mid = bits_with(32, true);
        mid[5] = true;
        assert!(matches!(
            engine.process_bits(mid, &cfg),
            TriggerOutcome::None
        ));

        // Cut ends together with disc replace (P005=ON, P040=OFF):
        // elapsed time is recorded, but count must remain 5.
        let end_with_disc = bits_with(5, true);
        match engine.process_bits(end_with_disc, &cfg) {
            TriggerOutcome::Stopped(rec, msg) => {
                assert_eq!(rec.count, 5);
                assert!(msg.contains("디스크 교체"));
                assert!(msg.contains("카운트 5 유지"));
            }
            _ => panic!("expected Stopped outcome when cut ends with disc replace"),
        }
        assert_eq!(engine.cut_count(), 5);
        assert_eq!(engine.phase(), TimerPhase::Completed);
        assert_eq!(engine.history().len(), 1);
        assert_eq!(engine.last_cut().unwrap().count, 5);

        // After disc replacement (P005=OFF), next normal cut increments count to 6.
        assert!(matches!(
            engine.process_bits([false; 48], &cfg),
            TriggerOutcome::None
        ));
        assert!(matches!(
            engine.process_bits(bits_with(32, true), &cfg),
            TriggerOutcome::Started(_)
        ));
        match engine.process_bits([false; 48], &cfg) {
            TriggerOutcome::Stopped(rec, msg) => {
                assert_eq!(rec.count, 6);
                assert!(!msg.contains("디스크 교체"));
            }
            _ => panic!("expected normal Stopped outcome after disc replacement"),
        }
        assert_eq!(engine.cut_count(), 6);
        assert_eq!(engine.history().len(), 2);
    }

    #[test]
    fn cut_end_with_disc_replace_on_first_cut_stays_zero() {
        let mut engine = CuttingTimerEngine::new(0);
        let cfg = TriggerConfig {
            auto_enabled: true,
            start_bit_idx: 32, // P040
            start_edge: TriggerEdge::OnRising,
            end_bit_idx: 32, // P040
            end_edge: TriggerEdge::OnFalling,
            disc_conditions: vec![SignalCondition {
                bit_idx: 5, // P005
                active_on: true,
            }],
            complete_conditions: Vec::new(),
            counter_reset_conditions: Vec::new(),
        };

        assert!(matches!(
            engine.process_bits([false; 48], &cfg),
            TriggerOutcome::None
        ));
        assert!(matches!(
            engine.process_bits(bits_with(32, true), &cfg),
            TriggerOutcome::Started(_)
        ));
        // Both cut end (P040 falling) and disc replace (P005 rising) on the exact same poll
        match engine.process_bits(bits_with(5, true), &cfg) {
            TriggerOutcome::Stopped(rec, msg) => {
                assert_eq!(rec.count, 0);
                assert!(msg.contains("카운트 0 유지"));
            }
            _ => panic!("expected Stopped outcome"),
        }
        assert_eq!(engine.cut_count(), 0);
        assert_eq!(engine.history().len(), 1);
    }
}