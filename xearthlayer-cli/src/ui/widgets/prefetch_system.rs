//! Prefetch system status widget.
//!
//! Two lines: the prefetcher's state with its flight phase and cycle size,
//! and the prefetch lane's backlog: a burn-down of the last two minutes and
//! the tiles left. How busy the units are is the Processors pane's; this
//! pane says how much prefetch work is left, in grey, so it never competes
//! with that pane's colours. FUSE latency is a demand-side figure and lives
//! in the Scenery System pane.

use std::time::{Duration, Instant};

use ratatui::{
    buffer::Buffer,
    layout::Rect,
    style::{Color, Style},
    text::{Line, Span},
    widgets::{Paragraph, Widget},
};
use xearthlayer::prefetch::{DetailedPrefetchStats, FlightPhase, PrefetchState};

use super::primitives::SparklineHistory;

const LABEL_COLOR: Color = Color::DarkGray;

/// Cells in the burn-down: one per [`SAMPLE_PERIOD`], two minutes in all.
/// A batch of a thousand tiles drains in 30 to 60 s in flight, so a dozen
/// seconds showed a level line, never its fall.
pub const BACKLOG_SPARKLINE_WIDTH: usize = 24;

/// How long one burn-down cell covers: the mean backlog over it.
const SAMPLE_PERIOD: Duration = Duration::from_secs(5);

/// The prefetch lane's tiles: running, and waiting for admission (a full
/// group, the demand pause or the governor's rate).
#[derive(Debug, Clone, Copy)]
pub struct LaneView {
    pub running: usize,
    pub queued: usize,
}

impl LaneView {
    /// The tiles the lane has still to finish.
    fn outstanding(&self) -> usize {
        self.running + self.queued
    }
}

/// The lane's backlog over the last [`BACKLOG_SPARKLINE_WIDTH`] sample
/// periods, one cell per period, each the mean of the samples the dashboard
/// recorded during it. The period in progress counts as the newest cell, so
/// a change shows on the next draw rather than a period later.
#[derive(Debug, Clone)]
pub struct LaneHistory {
    /// Closed periods, oldest first.
    closed: SparklineHistory,
    /// When the open period began; `None` before the first sample.
    open_since: Option<Instant>,
    /// Sum and count of the open period's samples.
    open_sum: f64,
    open_count: u32,
}

impl Default for LaneHistory {
    fn default() -> Self {
        Self::new()
    }
}

impl LaneHistory {
    pub fn new() -> Self {
        Self {
            closed: SparklineHistory::new(BACKLOG_SPARKLINE_WIDTH),
            open_since: None,
            open_sum: 0.0,
            open_count: 0,
        }
    }

    /// Record the lane as seen at `now`. A sample a full period or more
    /// after the open period began closes that period first.
    pub fn record(&mut self, lane: LaneView, now: Instant) {
        match self.open_since {
            Some(since) if now.duration_since(since) >= SAMPLE_PERIOD => {
                self.closed.push(self.open_mean());
                self.open_since = Some(now);
                self.open_sum = 0.0;
                self.open_count = 0;
            }
            Some(_) => {}
            None => self.open_since = Some(now),
        }
        self.open_sum += lane.outstanding() as f64;
        self.open_count += 1;
    }

    fn open_mean(&self) -> f64 {
        if self.open_count == 0 {
            0.0
        } else {
            self.open_sum / f64::from(self.open_count)
        }
    }

    /// The cells to draw, oldest first: the closed periods that fit beside
    /// the open one, then the open one. Empty before the first sample.
    pub fn cells(&self) -> Vec<f64> {
        if self.open_since.is_none() {
            return Vec::new();
        }
        let closed = self.closed.values();
        let keep = closed.len().min(BACKLOG_SPARKLINE_WIDTH - 1);
        let mut cells = closed[closed.len() - keep..].to_vec();
        cells.push(self.open_mean());
        cells
    }

    /// The cells as a sparkline of fixed width, scaled against the highest
    /// cell in the window, so a burst always starts at full height and its
    /// fall reads as a burn-down; the count beside it gives its size.
    /// Padded on the left while the history is short.
    pub fn sparkline(&self) -> String {
        let cells = self.cells();
        if cells.is_empty() {
            return " ".repeat(BACKLOG_SPARKLINE_WIDTH);
        }
        let drawn = SparklineHistory::render_sparkline(&cells);
        let padding = BACKLOG_SPARKLINE_WIDTH.saturating_sub(drawn.chars().count());
        format!("{}{drawn}", " ".repeat(padding))
    }
}

/// Widget displaying prefetch system status.
pub struct PrefetchSystemWidget<'a> {
    state: &'a PrefetchState,
    phase: FlightPhase,
    stats: Option<&'a DetailedPrefetchStats>,
    lane: LaneView,
    history: Option<&'a LaneHistory>,
}

impl<'a> PrefetchSystemWidget<'a> {
    pub fn new(
        state: &'a PrefetchState,
        phase: FlightPhase,
        stats: Option<&'a DetailedPrefetchStats>,
        lane: LaneView,
    ) -> Self {
        Self {
            state,
            phase,
            stats,
            lane,
            history: None,
        }
    }

    /// Show the lane's recent backlog as a burn-down before the count.
    pub fn with_history(mut self, history: &'a LaneHistory) -> Self {
        self.history = Some(history);
        self
    }

    fn state_color(&self) -> Color {
        match self.state {
            PrefetchState::Disabled | PrefetchState::Idle => Color::DarkGray,
            PrefetchState::PausedForDemand => Color::Magenta,
            PrefetchState::Throttled { .. } => Color::Yellow,
            PrefetchState::HoldingTakeoff | PrefetchState::DeferredLoad => Color::Yellow,
            PrefetchState::Ramping { .. } => Color::Cyan,
            PrefetchState::Active => Color::Green,
        }
    }

    fn state_line(&self) -> Line<'static> {
        let color = self.state_color();
        let per_cycle = self.stats.map_or(0, |s| s.tiles_submitted_last_cycle);
        Line::from(vec![
            Span::styled("   Prefetch: ", Style::default().fg(LABEL_COLOR)),
            Span::styled("● ", Style::default().fg(color)),
            Span::styled(self.state.label(), Style::default().fg(color)),
            Span::styled(
                format!(" │ {} │ {per_cycle}/cyc", self.phase),
                Style::default().fg(LABEL_COLOR),
            ),
        ])
    }

    /// The lane's tiles still to finish: the burn-down when given a
    /// history, then the count, all in grey. The label is as wide as the
    /// state row's so the two rows' values align.
    fn backlog_line(&self) -> Line<'static> {
        let grey = Style::default().fg(LABEL_COLOR);
        let mut spans = vec![Span::styled("    Backlog: ", grey)];
        if let Some(history) = self.history {
            spans.push(Span::styled(history.sparkline(), grey));
            spans.push(Span::styled(" │ ", grey));
        }
        spans.push(Span::styled(
            format!("{} tiles", group_thousands(self.lane.outstanding())),
            grey,
        ));
        Line::from(spans)
    }
}

impl Widget for PrefetchSystemWidget<'_> {
    fn render(self, area: Rect, buf: &mut Buffer) {
        let text = vec![self.state_line(), self.backlog_line()];
        Paragraph::new(text).render(area, buf);
    }
}

fn group_thousands(n: usize) -> String {
    let digits = n.to_string();
    let mut out = String::with_capacity(digits.len() + digits.len() / 3);
    for (i, c) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(c);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use xearthlayer::prefetch::FlightPhase;

    const LANE: LaneView = LaneView {
        running: 28,
        queued: 1_904,
    };

    fn render(widget: PrefetchSystemWidget<'_>) -> (Buffer, String) {
        let area = Rect::new(0, 0, 100, 3);
        let mut buf = Buffer::empty(area);
        widget.render(area, &mut buf);
        let mut out = String::new();
        for y in 0..area.height {
            for x in 0..area.width {
                out.push_str(buf[(x, y)].symbol());
            }
            out.push('\n');
        }
        (buf, out)
    }

    fn widget_with(state: &PrefetchState, lane: LaneView) -> PrefetchSystemWidget<'_> {
        PrefetchSystemWidget::new(state, FlightPhase::Cruise, None, lane)
    }

    /// A row as rendered, from its label onwards.
    fn row<'a>(out: &'a str, label: &str) -> &'a str {
        out.lines()
            .find(|l| l.contains(label))
            .unwrap_or_else(|| panic!("no {label} row in:\n{out}"))
            .trim_end()
    }

    /// A lane with `outstanding` tiles, all waiting.
    fn lane(outstanding: usize) -> LaneView {
        LaneView {
            running: 0,
            queued: outstanding,
        }
    }

    fn secs(n: u64) -> Duration {
        Duration::from_secs(n)
    }

    #[test]
    fn has_no_latency_row() {
        let state = PrefetchState::Active;
        let (_, out) = render(widget_with(&state, LANE));
        assert!(
            !out.contains("Latency:"),
            "latency lives in Scenery System, got:\n{out}"
        );
    }

    #[test]
    fn renders_the_state_label() {
        let state = PrefetchState::PausedForDemand;
        let (_, out) = render(widget_with(&state, LANE));
        assert!(out.contains("Paused (demand)"), "got:\n{out}");
    }

    /// The Processors pane shows how busy the units are; this pane shows
    /// how much prefetch work is left, and no meter.
    #[test]
    fn renders_the_backlog_and_no_utilization() {
        let state = PrefetchState::Active;
        let (_, out) = render(widget_with(&state, LANE));
        // Running and waiting tiles: 28 + 1,904.
        assert_eq!(row(&out, "Backlog:"), "    Backlog: 1,932 tiles");
        assert!(!out.contains("Utilization"), "got:\n{out}");
        assert!(!out.contains('%'), "no percentage, got:\n{out}");
    }

    #[test]
    fn the_two_rows_align_their_values() {
        let state = PrefetchState::Active;
        let (_, out) = render(widget_with(&state, LANE));
        let prefetch = row(&out, "Prefetch:");
        let backlog = row(&out, "Backlog:");
        let column = |r: &str, label: &str| r.find(label).unwrap() + label.len();
        assert_eq!(
            column(prefetch, "Prefetch: "),
            column(backlog, "Backlog: "),
            "rows:\n{prefetch}\n{backlog}"
        );
    }

    /// The burn-down sits between the label and the count, in the label's
    /// grey so it never competes with the Processors pane's colours.
    #[test]
    fn renders_the_burn_down_in_grey_between_the_label_and_the_count() {
        let state = PrefetchState::Active;
        let t0 = Instant::now();
        let mut history = LaneHistory::new();
        history.record(lane(1_000), t0);
        history.record(lane(500), t0 + secs(5));
        history.record(lane(0), t0 + secs(10));
        let (buf, out) = render(widget_with(&state, LANE).with_history(&history));
        let padding = " ".repeat(BACKLOG_SPARKLINE_WIDTH - 3);
        assert_eq!(
            row(&out, "Backlog:"),
            format!("    Backlog: {padding}█▅▁ │ 1,932 tiles")
        );
        let label = "    Backlog: ".chars().count() as u16;
        let newest = label + BACKLOG_SPARKLINE_WIDTH as u16 - 1;
        let y = out.lines().position(|l| l.contains("Backlog:")).unwrap() as u16;
        assert_eq!(buf[(newest - 2, y)].fg, LABEL_COLOR, "the graph is grey");
        let count = newest + " │ ".chars().count() as u16 + 1;
        assert_eq!(buf[(count, y)].fg, LABEL_COLOR, "the count is grey");
    }

    #[test]
    fn a_cell_is_the_mean_backlog_of_its_five_seconds() {
        let t0 = Instant::now();
        let mut history = LaneHistory::new();
        for second in 0..5 {
            // 100, 200, 300, 400, 500 tiles: a mean of 300.
            history.record(lane(100 * (second as usize + 1)), t0 + secs(second));
        }
        history.record(lane(40), t0 + secs(5));
        assert_eq!(history.cells(), vec![300.0, 40.0]);
    }

    #[test]
    fn counts_running_and_waiting_tiles() {
        let t0 = Instant::now();
        let mut history = LaneHistory::new();
        history.record(LANE, t0);
        assert_eq!(history.cells(), vec![1_932.0]);
    }

    /// A burst always starts at full height, however small: the count
    /// beside it gives its size.
    #[test]
    fn scales_against_the_peak_in_the_window() {
        let t0 = Instant::now();
        let mut history = LaneHistory::new();
        history.record(lane(8), t0);
        history.record(lane(4), t0 + secs(5));
        let padding = " ".repeat(BACKLOG_SPARKLINE_WIDTH - 2);
        assert_eq!(history.sparkline(), format!("{padding}█▅"));
    }

    #[test]
    fn keeps_the_last_two_minutes() {
        assert_eq!(
            BACKLOG_SPARKLINE_WIDTH as u64 * SAMPLE_PERIOD.as_secs(),
            120
        );
        let t0 = Instant::now();
        let mut history = LaneHistory::new();
        for cell in 0..40u64 {
            // A large burst that drained 30 cells ago, then a small one.
            let outstanding = match cell {
                0..5 => 5_000,
                5..34 => 0,
                _ => 10,
            };
            history.record(lane(outstanding), t0 + secs(cell * 5));
        }
        assert_eq!(history.cells().len(), BACKLOG_SPARKLINE_WIDTH);
        // The large burst has left the window, so the small one is full height.
        assert!(
            history.sparkline().ends_with("██████"),
            "{}",
            history.sparkline()
        );
    }

    #[test]
    fn an_idle_lane_draws_a_flat_line() {
        let t0 = Instant::now();
        let mut history = LaneHistory::new();
        history.record(lane(0), t0);
        history.record(lane(0), t0 + secs(5));
        assert!(
            history.sparkline().ends_with("▁▁"),
            "{}",
            history.sparkline()
        );
    }
}
