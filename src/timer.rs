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

    pub fn matches(&self, prev: bool, curr: bool) -> bool {
        match self {
            TriggerEdge::OnRising => !prev && curr,
            TriggerEdge::OnFalling => prev && !curr,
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
// TriggerConfig
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct TriggerConfig {
    pub auto_enabled: bool,
    pub start_bit_idx: usize,
    pub start_edge: TriggerEdge,
    pub end_bit_idx: usize,
    pub end_edge: TriggerEdge,
}

impl Default for TriggerConfig {
    fn default() -> Self {
        Self {
            auto_enabled: true,
            start_bit_idx: 32,
            start_edge: TriggerEdge::OnRising,
            end_bit_idx: 32,
            end_edge: TriggerEdge::OnFalling,
        }
    }
}

// ---------------------------------------------------------------------------
// Constants
// ---------------------------------------------------------------------------

pub const MAX_HISTORY_ROWS: usize = 500;

// ---------------------------------------------------------------------------
// TriggerOutcome
// ---------------------------------------------------------------------------

pub enum TriggerOutcome {
    None,
    Started(String),
    Stopped(CutRecord, String),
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
        }
    }

    /// Called on connect / disconnect / reconnect so that edges spanning a
    /// reconnection never fire spuriously.
    pub fn clear_prev_bits(&mut self) {
        self.prev_bits = None;
    }

    pub fn phase(&self) -> TimerPhase {
        self.phase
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

    pub fn history(&self) -> &VecDeque<CutRecord> {
        &self.history
    }

    /// Start the timer manually.  Returns `None` when already running.
    pub fn start_manual(&mut self) -> Option<String> {
        if self.phase == TimerPhase::Running {
            return None;
        }
        self.start_instant = Some(Instant::now());
        self.start_wall = Local::now().format("%Y-%m-%d %H:%M:%S").to_string();
        self.phase = TimerPhase::Running;
        Some("▶ 타이머 시작".into())
    }

    /// Stop the timer manually.  Returns `None` when not running.
    pub fn stop_manual(&mut self) -> Option<(CutRecord, String)> {
        if self.phase != TimerPhase::Running {
            return None;
        }
        let elapsed = self
            .start_instant
            .map(|t| t.elapsed().as_secs_f64())
            .unwrap_or(0.0);
        let end_wall = Local::now().format("%Y-%m-%d %H:%M:%S").to_string();

        self.cut_count += 1;
        self.last_elapsed_secs = elapsed;
        self.phase = TimerPhase::Completed;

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

        Some((record, format!("■ 타이머 종료: {:.2} 초", elapsed)))
    }

    /// Reset the phase back to Idle.  Does **not** clear history or cut_count.
    pub fn reset(&mut self) {
        self.phase = TimerPhase::Idle;
        self.start_instant = None;
        self.last_elapsed_secs = 0.0;
    }

    /// Feed the latest 48-bit snapshot and evaluate auto-trigger edges.
    pub fn process_bits(
        &mut self,
        curr_bits: [bool; 48],
        cfg: &TriggerConfig,
    ) -> TriggerOutcome {
        let mut outcome = TriggerOutcome::None;

        if cfg.auto_enabled {
            if let Some(prev) = self.prev_bits {
                if self.phase != TimerPhase::Running {
                    // Check start edge
                    if cfg.start_edge.matches(
                        prev[cfg.start_bit_idx],
                        curr_bits[cfg.start_bit_idx],
                    ) {
                        if let Some(msg) = self.start_manual() {
                            outcome = TriggerOutcome::Started(msg);
                        }
                    }
                } else {
                    // Check end edge
                    if cfg.end_edge.matches(
                        prev[cfg.end_bit_idx],
                        curr_bits[cfg.end_bit_idx],
                    ) {
                        if let Some((record, msg)) = self.stop_manual() {
                            outcome = TriggerOutcome::Stopped(record, msg);
                        }
                    }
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
}
