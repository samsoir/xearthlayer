//! Scenery system widget with 3-column layout.
//!
//! Consolidates FUSE request rates (X-Plane requests), active tile queue,
//! and job executor throughput into a unified "Scenery System" panel.
//!
//! Layout:
//! ```text
//! ┌────────────────┬────────────────────────────┬────────────────┐
//! │ TILE REQUESTS  │        QUEUE (3/12)        │ TILE PROCESSING│
//! │ [sparkline]    │ 140E,35S ████████░░ 50%    │ [sparkline]    │
//! │ Req/s: 12.5    │ 140E,36S ████░░░░░░ 25%    │ Done/s: 10.2   │
//! │ Pressure: Δ+2/s│ 140E,37S ░░░░░░░░░░  0%    │ Active: 8/32   │
//! │ Error Rate: 0% │                            │ Error Rate: 0% │
//! │                │ 140E,38S ░░░░░░░░░░  0%    │                │
//! │ Latency: p50 180ms │ p95 1.4s │ max 3.9s │ 97% cached          │
//! └────────────────┴────────────────────────────┴────────────────┘
//! ```
//!
//! The latency row spans the full width because its figures do not fit in
//! one column, and it takes a row of its own because the QUEUE column can
//! fill every row above it.

use ratatui::{
    buffer::Buffer,
    layout::{Constraint, Layout, Rect},
    style::{Color, Style},
    text::{Line, Span},
    widgets::{Paragraph, Widget},
};
use xearthlayer::metrics::TelemetrySnapshot;
use xearthlayer::runtime::{HealthSnapshot, RegionProgressEntry};

use super::fuse_latency::FuseLatencyWidget;
use super::primitives::{Sparkline, SparklineHistory};

/// Characters for progress bar rendering (used in QUEUE column).
const PROGRESS_FULL: char = '█';
const PROGRESS_EMPTY: char = '░';

/// Width of the progress bar in characters.
const PROGRESS_BAR_WIDTH: usize = 10;

/// History tracking for scenery system metrics.
///
/// Maintains rolling histories for FUSE request rates and job completion
/// rates, enabling sparkline visualization and rate calculations.
#[derive(Debug, Clone)]
pub struct SceneryHistory {
    /// FUSE request rate history.
    request_history: SparklineHistory,
    /// Job completion rate history.
    completion_history: SparklineHistory,
    /// Previous snapshot values for delta calculation.
    prev_fuse_requests: u64,
    prev_jobs_completed: u64,
}

impl SceneryHistory {
    /// Create new scenery history with specified sample count.
    pub fn new(max_samples: usize) -> Self {
        Self {
            request_history: SparklineHistory::new(max_samples),
            completion_history: SparklineHistory::new(max_samples),
            prev_fuse_requests: 0,
            prev_jobs_completed: 0,
        }
    }

    /// Update history with new telemetry snapshot.
    pub fn update(&mut self, snapshot: &TelemetrySnapshot, sample_interval: f64) {
        if sample_interval <= 0.0 {
            return;
        }

        // Calculate deltas
        let fuse_delta = snapshot
            .fuse_tiles_served
            .saturating_sub(self.prev_fuse_requests);
        let jobs_delta = snapshot
            .jobs_completed
            .saturating_sub(self.prev_jobs_completed);

        // Calculate rates
        let request_rate = fuse_delta as f64 / sample_interval;
        let completion_rate = jobs_delta as f64 / sample_interval;

        // Store current values for next delta
        self.prev_fuse_requests = snapshot.fuse_tiles_served;
        self.prev_jobs_completed = snapshot.jobs_completed;

        // Push to histories
        self.request_history.push(request_rate);
        self.completion_history.push(completion_rate);
    }

    /// Get request rate sparkline string.
    pub fn request_sparkline(&self) -> String {
        self.request_history.to_sparkline()
    }

    /// Get completion rate sparkline string.
    pub fn completion_sparkline(&self) -> String {
        self.completion_history.to_sparkline()
    }

    /// Get current request rate (requests/s).
    pub fn current_request_rate(&self) -> f64 {
        self.request_history.current()
    }

    /// Get current completion rate (jobs/s).
    pub fn current_completion_rate(&self) -> f64 {
        self.completion_history.current()
    }

    /// Calculate pressure (requests - completions per second).
    ///
    /// Positive pressure indicates more requests than completions,
    /// meaning the queue is growing.
    pub fn pressure(&self) -> f64 {
        self.current_request_rate() - self.current_completion_rate()
    }
}

/// Widget displaying scenery system status with 3 columns.
///
/// Left column shows TILE REQUESTS (FUSE interface activity).
/// Middle column shows QUEUE (active tile progress).
/// Right column shows TILE PROCESSING (job executor throughput).
pub struct ScenerySystemWidget<'a> {
    snapshot: &'a TelemetrySnapshot,
    health: Option<&'a HealthSnapshot>,
    history: Option<&'a SceneryHistory>,
    tile_progress: &'a [RegionProgressEntry],
    latency: Option<FuseLatencyWidget>,
}

impl<'a> ScenerySystemWidget<'a> {
    /// Create a new scenery system widget.
    pub fn new(snapshot: &'a TelemetrySnapshot) -> Self {
        Self {
            snapshot,
            health: None,
            history: None,
            tile_progress: &[],
            latency: None,
        }
    }

    /// FUSE generation latency, rendered on the last row below the columns.
    pub fn with_latency(mut self, latency: FuseLatencyWidget) -> Self {
        self.latency = Some(latency);
        self
    }

    /// Set health snapshot for additional metrics.
    pub fn with_health(mut self, health: Option<&'a HealthSnapshot>) -> Self {
        self.health = health;
        self
    }

    /// Set history for sparkline display.
    pub fn with_history(mut self, history: &'a SceneryHistory) -> Self {
        self.history = Some(history);
        self
    }

    /// Set tile progress entries for QUEUE column.
    pub fn with_tile_progress(mut self, entries: &'a [RegionProgressEntry]) -> Self {
        self.tile_progress = entries;
        self
    }

    /// Render a single metrics column.
    fn render_column(
        area: Rect,
        buf: &mut Buffer,
        title: &str,
        title_color: Color,
        sparkline_data: &str,
        sparkline_color: Color,
        metrics: &[(&str, String, Color)],
    ) {
        // Row 1: Title (centered)
        if area.height >= 1 {
            let title_line = Line::from(Span::styled(
                format!("{:^width$}", title, width = area.width as usize),
                Style::default().fg(title_color),
            ));
            Paragraph::new(title_line).render(Rect { height: 1, ..area }, buf);
        }

        // Row 2: Sparkline (centered)
        if area.height >= 2 {
            Sparkline::new(sparkline_data)
                .fg(sparkline_color)
                .centered()
                .render(
                    Rect {
                        x: area.x,
                        y: area.y + 1,
                        width: area.width,
                        height: 1,
                    },
                    buf,
                );
        }

        // Rows 3+: Metrics
        for (i, (label, value, color)) in metrics.iter().enumerate() {
            let row = 2 + i as u16;
            if area.height > row {
                let metric_line = Line::from(vec![
                    Span::styled(
                        format!("  {}: ", label),
                        Style::default().fg(Color::DarkGray),
                    ),
                    Span::styled(value.clone(), Style::default().fg(*color)),
                ]);
                Paragraph::new(metric_line).render(
                    Rect {
                        x: area.x,
                        y: area.y + row,
                        width: area.width,
                        height: 1,
                    },
                    buf,
                );
            }
        }
    }
}

impl Widget for ScenerySystemWidget<'_> {
    fn render(self, area: Rect, buf: &mut Buffer) {
        // The latency row, when present, takes the bottom row; the columns
        // keep everything above it.
        let area = match self.latency {
            Some(latency) if area.height > 1 => {
                let [columns, latency_row] =
                    Layout::vertical([Constraint::Min(0), Constraint::Length(1)]).areas(area);
                latency.render(latency_row, buf);
                columns
            }
            _ => area,
        };

        // Get sparklines and rates from history
        let (request_sparkline, request_rate, completion_sparkline, completion_rate, pressure) =
            if let Some(history) = self.history {
                (
                    history.request_sparkline(),
                    history.current_request_rate(),
                    history.completion_sparkline(),
                    history.current_completion_rate(),
                    history.pressure(),
                )
            } else {
                (
                    "▁▁▁▁▁▁▁▁▁▁▁▁".to_string(),
                    0.0,
                    "▁▁▁▁▁▁▁▁▁▁▁▁".to_string(),
                    0.0,
                    0.0,
                )
            };

        // Calculate error rates. A tile request's error is X-Plane getting
        // no usable tile: an incomplete tile, or the placeholder for a
        // failed job or at the timeout. Chunks the provider has no imagery
        // for (404, water) never make a tile incomplete, and chunk failures
        // have their own rate in the Input/Output pane (#523).
        let tile_requests = self.snapshot.fuse_tile_requests();
        let request_error_rate = if tile_requests > 0 {
            (self.snapshot.fuse_tiles_unusable() as f64 / tile_requests as f64) * 100.0
        } else {
            0.0
        };

        let job_error_rate = if self.snapshot.jobs_submitted > 0 {
            (self.snapshot.jobs_failed as f64 / self.snapshot.jobs_submitted as f64) * 100.0
        } else {
            0.0
        };

        // Split into 3 columns: TILE REQUESTS | QUEUE | TILE PROCESSING
        let columns = Layout::horizontal([
            Constraint::Ratio(1, 3),
            Constraint::Ratio(1, 3),
            Constraint::Ratio(1, 3),
        ])
        .split(area);

        // Determine colors based on activity and thresholds
        let pressure_color = if pressure > 10.0 {
            Color::Red
        } else if pressure > 5.0 {
            Color::Yellow
        } else {
            Color::Green
        };

        let request_sparkline_color = if request_rate > 0.0 {
            Color::Cyan
        } else {
            Color::DarkGray
        };

        let completion_sparkline_color = if completion_rate > 0.0 {
            Color::Green
        } else {
            Color::DarkGray
        };

        // Left column: TILE REQUESTS
        Self::render_column(
            columns[0],
            buf,
            "TILE REQUESTS",
            Color::Cyan,
            &request_sparkline,
            request_sparkline_color,
            &[
                ("Req/s", format!("{:.1}", request_rate), Color::Cyan),
                ("Pressure", format!("Δ{:+.0}/s", pressure), pressure_color),
                (
                    "Error Rate",
                    format!("{:.1}%", request_error_rate),
                    Self::error_rate_color(request_error_rate),
                ),
            ],
        );

        // Middle column: QUEUE (active tile progress)
        Self::render_queue_column(columns[1], buf, self.tile_progress);

        // Right column: TILE PROCESSING
        Self::render_column(
            columns[2],
            buf,
            "TILE PROCESSING",
            Color::Green,
            &completion_sparkline,
            completion_sparkline_color,
            &[
                ("Done/s", format!("{:.1}", completion_rate), Color::Green),
                (
                    "Error Rate",
                    format!("{:.1}%", job_error_rate),
                    Self::error_rate_color(job_error_rate),
                ),
            ],
        );
    }
}

impl ScenerySystemWidget<'_> {
    /// Get color for error rate based on threshold.
    fn error_rate_color(rate: f64) -> Color {
        if rate > 5.0 {
            Color::Red
        } else if rate > 1.0 {
            Color::Yellow
        } else {
            Color::Green
        }
    }

    /// Render the QUEUE column showing active tile progress by DSF region.
    fn render_queue_column(area: Rect, buf: &mut Buffer, entries: &[RegionProgressEntry]) {
        // Row 1: Title
        if area.height >= 1 {
            let title_line = Line::from(Span::styled(
                format!("{:^width$}", "QUEUE", width = area.width as usize),
                Style::default().fg(Color::Yellow),
            ));
            Paragraph::new(title_line).render(Rect { height: 1, ..area }, buf);
        }

        // Row 2: Empty line for spacing
        // Row 3+: Region progress entries
        if entries.is_empty() {
            if area.height >= 3 {
                let placeholder = Line::from(Span::styled(
                    format!(
                        "{:^width$}",
                        "No tiles in progress",
                        width = area.width as usize
                    ),
                    Style::default().fg(Color::DarkGray),
                ));
                Paragraph::new(placeholder).render(
                    Rect {
                        x: area.x,
                        y: area.y + 2,
                        width: area.width,
                        height: 1,
                    },
                    buf,
                );
            }
            return;
        }

        for (i, entry) in entries.iter().take(4).enumerate() {
            let row = 2 + i as u16;
            if area.height <= row {
                break;
            }

            let percent = entry.progress_percent();
            let progress_bar = Self::render_progress_bar(percent);
            let color = Self::progress_color(percent);

            // Format: "15E,48N  ████░░ 12/45  27%"
            let fraction = format!("{}/{}", entry.tiles_completed, entry.tiles_total);

            let line = Line::from(vec![
                Span::styled(
                    format!(" {:<9}", entry.format_coordinate()),
                    Style::default().fg(Color::White),
                ),
                Span::styled(progress_bar, Style::default().fg(color)),
                Span::styled(
                    format!(" {:>5} {:>3}%", fraction, percent),
                    Style::default().fg(color),
                ),
            ]);

            Paragraph::new(line).render(
                Rect {
                    x: area.x,
                    y: area.y + row,
                    width: area.width,
                    height: 1,
                },
                buf,
            );
        }
    }

    /// Render a progress bar string.
    fn render_progress_bar(percent: u8) -> String {
        let filled = ((percent as usize * PROGRESS_BAR_WIDTH) / 100).min(PROGRESS_BAR_WIDTH);
        let empty = PROGRESS_BAR_WIDTH - filled;

        format!(
            "{}{}",
            PROGRESS_FULL.to_string().repeat(filled),
            PROGRESS_EMPTY.to_string().repeat(empty)
        )
    }

    /// Get color based on progress percentage.
    fn progress_color(percent: u8) -> Color {
        match percent {
            0..=25 => Color::Yellow,
            26..=75 => Color::Cyan,
            _ => Color::Green,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ui::widgets::FuseLatencyWidget;
    use std::time::Duration;
    use xearthlayer::metrics::{DemandCounts, LatencySummary, RecentFuseDemand};

    fn render(widget: ScenerySystemWidget<'_>, height: u16) -> String {
        let area = Rect::new(0, 0, 120, height);
        let mut buf = Buffer::empty(area);
        widget.render(area, &mut buf);
        let mut out = String::new();
        for y in 0..area.height {
            for x in 0..area.width {
                out.push_str(buf[(x, y)].symbol());
            }
            out.push('\n');
        }
        out
    }

    #[test]
    fn renders_fuse_latency_on_its_own_row_below_the_columns() {
        let snapshot = TelemetrySnapshot::default();
        let summary = LatencySummary {
            median_us: 180_000,
            p95_us: 1_400_000,
            max_us: 3_900_000,
            count: 40,
        };
        let recent = RecentFuseDemand {
            latency: Some(summary),
            counts: DemandCounts {
                cached: 97,
                generated: 3,
                timeouts: 0,
            },
            since_last_wait: Some(Duration::ZERO),
        };
        let latency = FuseLatencyWidget::new(recent, Duration::from_secs(10));
        let out = render(ScenerySystemWidget::new(&snapshot).with_latency(latency), 7);

        let last = out.lines().last().unwrap();
        assert!(
            last.starts_with("  Latency: p50 180ms │ p95 1.4s │ max 3.9s │ 97% cached"),
            "latency is the last row, aligned with the TILE REQUESTS labels, got:\n{out}"
        );
        // The columns keep every row above it, including the QUEUE column's
        // fourth entry row.
        assert!(
            out.lines().nth(4).unwrap().contains("Error Rate"),
            "got:\n{out}"
        );
    }

    /// The TILE REQUESTS column's error rate, as rendered.
    fn tile_request_error_rate(snapshot: &TelemetrySnapshot) -> String {
        let out = render(ScenerySystemWidget::new(snapshot), 6);
        // The TILE REQUESTS column is the first third of the 120 columns.
        out.lines()
            .map(|line| line.chars().take(40).collect::<String>())
            .find_map(|column| {
                column
                    .split("Error Rate:")
                    .nth(1)
                    .map(|rate| rate.trim().to_string())
            })
            .expect("TILE REQUESTS has an error rate")
    }

    #[test]
    fn the_tile_error_rate_is_zero_without_requests() {
        assert_eq!(
            tile_request_error_rate(&TelemetrySnapshot::default()),
            "0.0%"
        );
    }

    /// #523: the share of X-Plane's tile requests that got no usable tile:
    /// incomplete tiles, the placeholder for failed jobs and timeouts.
    #[test]
    fn the_tile_error_rate_is_unusable_answers_over_requests() {
        let snapshot = TelemetrySnapshot {
            fuse_tiles_served: 190,
            fuse_tiles_incomplete: 4,
            fuse_tiles_failed: 3,
            fuse_session_timeouts: 10,
            ..Default::default()
        };

        // (4 + 3 + 10) / (190 + 10)
        assert_eq!(tile_request_error_rate(&snapshot), "8.5%");
    }

    /// The GO2 scene load at KSFO from #523: about 2,970 tile requests, 20
    /// incomplete, and 1,480 chunks failed with 404 over water out of about
    /// 762,000. The old rate divided the failed chunks by tiles served and
    /// read over 70%.
    #[test]
    fn the_go2_scene_load_reads_its_incomplete_share_not_its_chunk_failures() {
        let snapshot = TelemetrySnapshot {
            fuse_tiles_served: 2_970,
            fuse_tiles_incomplete: 20,
            chunks_failed: 1_480,
            chunks_downloaded: 762_000,
            ..Default::default()
        };

        assert_eq!(tile_request_error_rate(&snapshot), "0.7%");
    }

    #[test]
    fn without_latency_the_columns_use_the_whole_area() {
        let snapshot = TelemetrySnapshot::default();
        let out = render(ScenerySystemWidget::new(&snapshot), 6);
        assert!(!out.contains("Latency:"), "got:\n{out}");
    }
}
