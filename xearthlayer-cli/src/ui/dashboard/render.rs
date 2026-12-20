//! Main dashboard rendering.
//!
//! This module contains the top-level layout orchestration and header rendering.
//!
//! ## Layout v0.3.1
//!
//! ```text
//! ┌─────────────────────────────────────────────────────────┐
//! │ Header (3 lines)                                        │
//! ├─────────────────────────────────────────────────────────┤
//! │ Aircraft Position (5 lines)                             │
//! ├─────────────────────────────────────────────────────────┤
//! │ Prefetch System (4 lines) - state, capacity meter       │
//! ├─────────────────────────────────────────────────────────┤
//! │ Scenery System (9 lines) - 3-column                     │
//! │ TILE REQUESTS   │   QUEUE (3/12)   │  TILE PROCESSING   │
//! │ Latency: p50 │ p95 │ max │ cached │ timeouts            │
//! ├─────────────────────────────────────────────────────────┤
//! │ Processors (units + 2 lines) - CPU and GPU lines        │
//! ├─────────────────────────────────────────────────────────┤
//! │ Input/Output (8 lines) - 2-column                       │
//! │ NETWORK              │ DISK                             │
//! ├─────────────────────────────────────────────────────────┤
//! │ Caches (4 lines)                                        │
//! ├─────────────────────────────────────────────────────────┤
//! │ Status (8 lines) - frame rate, GPU, night, X-World Pro  │
//! └─────────────────────────────────────────────────────────┘
//! ```

use std::time::Duration;

use ratatui::{
    layout::{Constraint, Direction, Layout, Rect},
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{Block, Borders, Paragraph},
    Frame,
};
use xearthlayer::metrics::TelemetrySnapshot;
use xearthlayer::prefetch::{resolve_state, PrefetchStatusSnapshot, StateInputs};
use xearthlayer::runtime::{HealthSnapshot, RegionProgressEntry};
use xearthlayer::update::UpdateInfo;

use super::render_sections::inner_rect;
use super::state::{PrefetchLaneConfig, PrewarmProgress};
use super::utils::format_duration;
use crate::ui::symbols::SymbolSet;
use crate::ui::widgets::{
    AircraftPositionWidget, CacheConfig, CacheWidgetCompact, ComputeHistory, ComputeWidget,
    DiskHistory, FeatureStatus, FeatureStatusWidget, FuseLatencyWidget, InputOutputWidget,
    LaneHistory, LaneView, NetworkHistory, PrefetchSystemWidget, SceneryHistory,
    ScenerySystemWidget,
};
use xearthlayer::aircraft_position::AircraftPositionStatus;

/// Render the main dashboard UI to the frame.
///
/// # Layout v0.3.0
///
/// The new layout consolidates the old 8-section layout into 6 sections
/// with side-by-side panels for better information density.
#[allow(clippy::too_many_arguments)]
pub fn render_ui(
    frame: &mut Frame,
    snapshot: &TelemetrySnapshot,
    network_history: &NetworkHistory,
    scenery_history: &SceneryHistory,
    disk_history: &DiskHistory,
    lane_history: &LaneHistory,
    provider_name: &str,
    uptime: Duration,
    cache_config: &CacheConfig,
    prefetch_snapshot: &PrefetchStatusSnapshot,
    aircraft_position_status: &AircraftPositionStatus,
    control_plane_snapshot: Option<&HealthSnapshot>,
    confirmation_remaining: Option<Duration>,
    prewarm_status: Option<&PrewarmProgress>,
    prewarm_spinner: Option<char>,
    tile_progress_entries: &[RegionProgressEntry],
    update_info: Option<&UpdateInfo>,
    prefetch_lane: PrefetchLaneConfig,
    feature_status: Option<&FeatureStatus>,
    symbols: SymbolSet,
    frame_rate: Option<u16>,
    compute: &ComputeHistory,
) {
    let size = frame.area();

    // Build constraints dynamically — add a 1-line footer when an update is available
    let mut constraints = vec![
        Constraint::Length(3),                        // Header
        Constraint::Length(5), // Aircraft Position (3 content lines + border + padding)
        Constraint::Length(4), // Prefetch System (2 content lines + border + padding)
        Constraint::Length(9), // Scenery System (3 columns + latency row + border + padding)
        Constraint::Length(compute.line_count() + 2), // Compute: a line per unit, border and padding
        Constraint::Length(8),                        // Input/Output (2-column)
        Constraint::Length(4),                        // Caches (2 content lines + border + padding)
        // Status: its lines, plus padding above and below and the borders
        Constraint::Length(feature_status.map_or(4, FeatureStatus::line_count) + 4),
    ];
    if update_info.is_some() {
        constraints.push(Constraint::Length(1)); // Update footer
    }
    constraints.push(Constraint::Min(0)); // Padding

    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .margin(0)
        .constraints(constraints)
        .split(size);

    // 1. Header
    render_header(frame, chunks[0], uptime, prewarm_status, prewarm_spinner);

    // 2. Aircraft Position (now using APT module)
    render_aircraft_position(frame, chunks[1], aircraft_position_status);

    // 3. Prefetch System (with restored padding)
    render_prefetch_system(
        frame,
        chunks[2],
        prefetch_snapshot,
        snapshot,
        lane_history,
        compute.throttled_by(),
    );

    // 4. Scenery System (3-column: REQUESTS | QUEUE | PROCESSING, then latency)
    let scenery_block = Block::default()
        .borders(Borders::TOP | Borders::LEFT | Borders::RIGHT)
        .border_style(Style::default().fg(Color::DarkGray))
        .title(Span::styled(
            " Scenery System ",
            Style::default().fg(Color::Blue),
        ));
    frame.render_widget(scenery_block, chunks[3]);
    let scenery_inner = inner_rect(chunks[3], 1, 1);
    frame.render_widget(
        ScenerySystemWidget::new(snapshot)
            .with_health(control_plane_snapshot)
            .with_history(scenery_history)
            .with_tile_progress(tile_progress_entries)
            .with_latency(fuse_latency(snapshot, prefetch_lane.generation_timeout)),
        scenery_inner,
    );

    // 5. Processors (#475): a line per unit, between the tiles and the I/O
    let compute_block = Block::default()
        .borders(Borders::TOP | Borders::LEFT | Borders::RIGHT)
        .border_style(Style::default().fg(Color::DarkGray))
        .title(Span::styled(
            " Processors ",
            Style::default().fg(Color::Blue),
        ));
    frame.render_widget(compute_block, chunks[4]);
    frame.render_widget(
        ComputeWidget::new(compute).with_symbols(symbols),
        inner_rect(chunks[4], 1, 1),
    );

    // 6. Input/Output (replaces Network + Chunk Tasks)
    let io_block = Block::default()
        .borders(Borders::TOP | Borders::LEFT | Borders::RIGHT)
        .border_style(Style::default().fg(Color::DarkGray))
        .title(Span::styled(
            " Input / Output ",
            Style::default().fg(Color::Blue),
        ));
    frame.render_widget(io_block, chunks[5]);
    let io_inner = inner_rect(chunks[5], 1, 1);
    frame.render_widget(
        InputOutputWidget::new(snapshot, network_history, provider_name)
            .with_disk_history(disk_history),
        io_inner,
    );

    // 7. Caches (compact format)
    let cache_block = Block::default()
        .borders(Borders::TOP | Borders::LEFT | Borders::RIGHT)
        .border_style(Style::default().fg(Color::DarkGray))
        .title(Span::styled(" Caches ", Style::default().fg(Color::Blue)));
    frame.render_widget(cache_block, chunks[6]);
    let cache_inner = inner_rect(chunks[6], 1, 1);
    frame.render_widget(
        CacheWidgetCompact::new(snapshot).with_config(cache_config.clone()),
        cache_inner,
    );

    // 8. Status (key features' state; closes the dashboard's frame)
    let status_block = Block::default()
        .borders(Borders::ALL)
        .border_style(Style::default().fg(Color::DarkGray))
        .title(Span::styled(" Status ", Style::default().fg(Color::Blue)));
    frame.render_widget(status_block, chunks[7]);
    if let Some(status) = feature_status {
        frame.render_widget(
            FeatureStatusWidget::new(status)
                .with_symbols(symbols)
                .with_frame_rate(frame_rate),
            inner_rect(chunks[7], 1, 2),
        );
    }

    // 9. Update available footer (conditional)
    if let Some(info) = update_info {
        render_update_footer(frame, chunks[8], info);
    }

    // Quit confirmation overlay (if active)
    if let Some(remaining) = confirmation_remaining {
        render_quit_confirmation(frame, size, remaining);
    }
}

/// Render the aircraft position section using APT module.
///
/// Shows position, accuracy, and provider connection status.
/// Layout matches the wireframe:
/// ```text
/// Position : 9.99°E, 53.63°N | Hdg: 090° | GS: 489kt | Alt: 33532ft
/// Accuracy : 10m (GPS)
/// GPS: * Connected
/// ```
fn render_aircraft_position(frame: &mut Frame, area: Rect, status: &AircraftPositionStatus) {
    let block = Block::default()
        .borders(Borders::TOP | Borders::LEFT | Borders::RIGHT)
        .border_style(Style::default().fg(Color::DarkGray))
        .title(Span::styled(
            " Aircraft Position ",
            Style::default().fg(Color::Magenta),
        ));

    frame.render_widget(block, area);
    let inner = inner_rect(area, 1, 1);

    frame.render_widget(AircraftPositionWidget::new(status), inner);
}

/// Render the prefetch system panel (new in v0.3.0).
fn render_prefetch_system(
    frame: &mut Frame,
    area: Rect,
    prefetch: &PrefetchStatusSnapshot,
    telemetry: &TelemetrySnapshot,
    lane_history: &LaneHistory,
    throttled_by: Option<&'static str>,
) {
    let block = Block::default()
        .borders(Borders::TOP | Borders::LEFT | Borders::RIGHT)
        .border_style(Style::default().fg(Color::DarkGray))
        .title(Span::styled(
            " Prefetch System ",
            Style::default().fg(Color::Yellow),
        ));

    frame.render_widget(block, area);
    let inner = inner_rect(area, 1, 1);

    // The pause and the lane's occupancy are published by the metrics side,
    // the governor's limit by the governor (#475); the coordinator sees none
    // of them.
    let lane_busy = prefetch.state_inputs.lane_busy
        || telemetry.prefetch_lane_running > 0
        || telemetry.prefetch_lane_queued > 0;
    let state = resolve_state(StateInputs {
        demand_paused: telemetry.prefetch_paused,
        throttled_by: throttled_by.or(prefetch.state_inputs.throttled_by),
        lane_busy,
        ..prefetch.state_inputs
    });
    let lane = lane_view(telemetry);

    frame.render_widget(
        PrefetchSystemWidget::new(
            &state,
            prefetch.state_inputs.phase,
            prefetch.detailed_stats.as_ref(),
            lane,
        )
        .with_history(lane_history),
        inner,
    );
}

/// The FUSE latency line for the Scenery System pane.
fn fuse_latency(telemetry: &TelemetrySnapshot, generation_timeout: Duration) -> FuseLatencyWidget {
    FuseLatencyWidget::new(telemetry.fuse_recent, generation_timeout)
        .with_session_timeouts(telemetry.fuse_session_timeouts)
        .with_session_cache_served(
            telemetry.fuse_memory_cache_hits + telemetry.fuse_dds_disk_cache_hits,
            telemetry.fuse_jobs_submitted,
        )
}

/// X-Plane's frame rate for the Status pane, shown only while telemetry is
/// connected: sim state keeps its last values after X-Plane goes away.
pub(super) fn displayed_frame_rate(
    telemetry: xearthlayer::aircraft_position::TelemetryStatus,
    sim: Option<&xearthlayer::aircraft_position::web_api::sim_state::SimState>,
) -> Option<u16> {
    match telemetry {
        xearthlayer::aircraft_position::TelemetryStatus::Connected => sim?.frame_rate,
        xearthlayer::aircraft_position::TelemetryStatus::Disconnected => None,
    }
}

/// The Provider line: the configured provider, with `(http/2)` while its
/// imagery hosts speak HTTP/2. HTTP/1.1, and a host not yet answered, show
/// the name alone.
pub(super) fn provider_label(
    provider: &str,
    protocol: Option<xearthlayer::provider::Protocol>,
) -> String {
    match protocol {
        Some(xearthlayer::provider::Protocol::Http2) => format!("{provider} (http/2)"),
        _ => provider.to_string(),
    }
}

/// The prefetch lane as the dashboard shows and records it: running and
/// waiting tiles from telemetry.
pub(super) fn lane_view(telemetry: &TelemetrySnapshot) -> LaneView {
    LaneView {
        running: telemetry.prefetch_lane_running,
        queued: telemetry.prefetch_lane_queued,
    }
}

/// Render the quit confirmation overlay banner.
pub fn render_quit_confirmation(frame: &mut Frame, area: Rect, remaining: Duration) {
    // Calculate banner position (centered, near top)
    let banner_width = 60u16;
    let banner_height = 5u16;
    let x = area.x + (area.width.saturating_sub(banner_width)) / 2;
    let y = area.y + 4; // Below header

    let banner_area = Rect {
        x,
        y,
        width: banner_width.min(area.width),
        height: banner_height,
    };

    // Clear the background
    let clear_block = Block::default().style(Style::default().bg(Color::Black));
    frame.render_widget(clear_block, banner_area);

    // Banner with warning styling
    let remaining_secs = remaining.as_secs();
    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(Style::default().fg(Color::Red))
        .style(Style::default().bg(Color::Black))
        .title(Span::styled(
            " ⚠ Confirm Quit ",
            Style::default().fg(Color::Red).add_modifier(Modifier::BOLD),
        ));

    let text = vec![
        Line::from(vec![Span::styled(
            "Quitting will crash X-Plane if scenery is loaded!",
            Style::default().fg(Color::Yellow),
        )]),
        Line::from(vec![
            Span::styled("Press ", Style::default().fg(Color::White)),
            Span::styled(
                "y",
                Style::default()
                    .fg(Color::Green)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(" or ", Style::default().fg(Color::White)),
            Span::styled(
                "q",
                Style::default()
                    .fg(Color::Green)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(" to quit, ", Style::default().fg(Color::White)),
            Span::styled(
                "n",
                Style::default()
                    .fg(Color::Cyan)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(" or ", Style::default().fg(Color::White)),
            Span::styled(
                "Esc",
                Style::default()
                    .fg(Color::Cyan)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(" to cancel", Style::default().fg(Color::White)),
            Span::styled(
                format!("  ({}s)", remaining_secs),
                Style::default().fg(Color::DarkGray),
            ),
        ]),
    ];

    let paragraph = Paragraph::new(text)
        .block(block)
        .alignment(ratatui::layout::Alignment::Center);

    frame.render_widget(paragraph, banner_area);
}

/// Render the update available footer line.
fn render_update_footer(frame: &mut Frame, area: Rect, info: &UpdateInfo) {
    let line = Line::from(vec![
        Span::styled(" Update available: ", Style::default().fg(Color::Yellow)),
        Span::styled(
            format!("v{}", info.current),
            Style::default().fg(Color::DarkGray),
        ),
        Span::styled(" \u{2192} ", Style::default().fg(Color::Yellow)),
        Span::styled(
            format!("v{}", info.latest),
            Style::default()
                .fg(Color::Green)
                .add_modifier(Modifier::BOLD),
        ),
        Span::styled(
            format!(" \u{2014} see {}", info.homepage),
            Style::default().fg(Color::DarkGray),
        ),
    ]);

    frame.render_widget(Paragraph::new(line), area);
}

/// Render the header bar with uptime and prewarm status.
pub fn render_header(
    frame: &mut Frame,
    area: Rect,
    uptime: Duration,
    prewarm_status: Option<&PrewarmProgress>,
    prewarm_spinner: Option<char>,
) {
    let uptime_str = format_duration(uptime);

    let header_block = Block::default()
        .borders(Borders::ALL)
        .border_style(Style::default().fg(Color::DarkGray))
        .title(Span::styled(
            format!(" X-Plane Earth Layer {} ", xearthlayer::VERSION),
            Style::default()
                .fg(Color::Cyan)
                .add_modifier(Modifier::BOLD),
        ))
        .title_alignment(ratatui::layout::Alignment::Left);

    // Build content based on whether prewarm is active
    let content = if let Some(prewarm) = prewarm_status {
        if prewarm.is_complete() {
            // Show completion message
            let (message, color) = if prewarm.was_cancelled {
                ("Pre-warming cancelled", Color::Red)
            } else {
                ("Pre-warming complete!", Color::Green)
            };
            Line::from(vec![
                Span::styled("✓ ", Style::default().fg(color)),
                Span::styled(message, Style::default().fg(color)),
                Span::styled(" (", Style::default().fg(Color::DarkGray)),
                Span::styled(
                    &prewarm.icao,
                    Style::default()
                        .fg(Color::White)
                        .add_modifier(Modifier::BOLD),
                ),
                Span::styled(
                    format!(" - {} tiles)", prewarm.tiles_loaded),
                    Style::default().fg(Color::DarkGray),
                ),
                Span::styled("  │  ", Style::default().fg(Color::DarkGray)),
                Span::styled("Uptime: ", Style::default().fg(Color::DarkGray)),
                Span::styled(&uptime_str, Style::default().fg(Color::White)),
                Span::styled("  │  Press ", Style::default().fg(Color::DarkGray)),
                Span::styled("q", Style::default().fg(Color::Yellow)),
                Span::styled(" to quit", Style::default().fg(Color::DarkGray)),
            ])
        } else {
            // Show progress
            let percent = (prewarm.progress_fraction() * 100.0) as u8;
            let spinner = prewarm_spinner.unwrap_or('⠋');
            Line::from(vec![
                Span::styled(format!("{} ", spinner), Style::default().fg(Color::Yellow)),
                Span::styled("Pre-warming ", Style::default().fg(Color::Yellow)),
                Span::styled(
                    &prewarm.icao,
                    Style::default()
                        .fg(Color::Green)
                        .add_modifier(Modifier::BOLD),
                ),
                Span::styled(
                    format!(
                        " {}/{} ({}%)",
                        prewarm.tiles_loaded, prewarm.total_tiles, percent
                    ),
                    Style::default().fg(Color::White),
                ),
                Span::styled("  │  ", Style::default().fg(Color::DarkGray)),
                Span::styled("Uptime: ", Style::default().fg(Color::DarkGray)),
                Span::styled(&uptime_str, Style::default().fg(Color::White)),
                Span::styled("  │  Press ", Style::default().fg(Color::DarkGray)),
                Span::styled("q", Style::default().fg(Color::Yellow)),
                Span::styled(" to quit, ", Style::default().fg(Color::DarkGray)),
                Span::styled("c", Style::default().fg(Color::Yellow)),
                Span::styled(" to cancel prewarm", Style::default().fg(Color::DarkGray)),
            ])
        }
    } else {
        Line::from(vec![
            Span::styled("Uptime: ", Style::default().fg(Color::DarkGray)),
            Span::styled(uptime_str, Style::default().fg(Color::White)),
            Span::styled("  │  Press ", Style::default().fg(Color::DarkGray)),
            Span::styled("q", Style::default().fg(Color::Yellow)),
            Span::styled(" to quit", Style::default().fg(Color::DarkGray)),
        ])
    };

    let uptime_text = Paragraph::new(content)
        .block(header_block)
        .alignment(ratatui::layout::Alignment::Right);

    frame.render_widget(uptime_text, area);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frame_rate_shows_only_while_telemetry_is_connected() {
        use xearthlayer::aircraft_position::web_api::sim_state::SimState;
        use xearthlayer::aircraft_position::TelemetryStatus;

        let sim = SimState {
            frame_rate: Some(45),
            ..SimState::default()
        };
        assert_eq!(
            displayed_frame_rate(TelemetryStatus::Connected, Some(&sim)),
            Some(45)
        );
        // Sim state keeps its last values after X-Plane goes away.
        assert_eq!(
            displayed_frame_rate(TelemetryStatus::Disconnected, Some(&sim)),
            None
        );
        assert_eq!(displayed_frame_rate(TelemetryStatus::Connected, None), None);
    }

    #[test]
    fn the_provider_line_names_http2_only() {
        use xearthlayer::provider::Protocol;

        assert_eq!(
            provider_label("bing", Some(Protocol::Http2)),
            "bing (http/2)"
        );
        assert_eq!(provider_label("go2", Some(Protocol::Http2)), "go2 (http/2)");
        assert_eq!(provider_label("apple", Some(Protocol::Http1)), "apple");
        assert_eq!(provider_label("bing", None), "bing", "before any answer");
    }

    #[test]
    fn lane_view_shows_the_lanes_running_and_waiting_tiles() {
        let telemetry = TelemetrySnapshot {
            prefetch_lane_load: 1.0,
            prefetch_lane_running: 28,
            prefetch_lane_queued: 1_904,
            ..TelemetrySnapshot::default()
        };
        let lane = lane_view(&telemetry);
        assert_eq!((lane.running, lane.queued), (28, 1_904));
    }

    /// The screen's text, one string per row, for a Processors pane of
    /// `gpus` GPU lines (the CPU's is always there).
    fn screen(
        gpus: usize,
        governor: Option<xearthlayer::prefetch::governor::GovernorReading>,
    ) -> Vec<String> {
        screen_at(110, gpus, governor)
    }

    /// As [`screen`], `width` columns wide.
    fn screen_at(
        width: u16,
        gpus: usize,
        governor: Option<xearthlayer::prefetch::governor::GovernorReading>,
    ) -> Vec<String> {
        use ratatui::{backend::TestBackend, Terminal};
        use std::time::Instant;
        use xearthlayer::dds::compute::{
            ComputeSnapshot, CpuUnitSnapshot, GpuUnitSnapshot, GpuUnitState,
        };

        // Names as the scheduler makes them, as wide as the name column
        // gets (`RTX 4090 01:00.0`, 16), so every line is drawn at its
        // widest (#475, Ruling 42).
        let functions: Vec<xearthlayer::system::GpuAdapter> = (0..3)
            .map(|f| xearthlayer::system::GpuAdapter {
                name: "NVIDIA GeForce RTX 4090".to_string(),
                kind: xearthlayer::system::GpuKind::Discrete,
                backend: "vulkan".to_string(),
                pci_bus: format!("0000:01:00.{f}"),
            })
            .collect();
        let names = xearthlayer::system::pane_names(
            &functions,
            &functions,
            xearthlayer::system::PANE_NAME_CHARS,
        );
        assert!(names.iter().all(|n| n.chars().count() == 16), "{names:?}");
        let gpu = |i: usize| GpuUnitSnapshot {
            name: names[i].clone(),
            state: GpuUnitState::Ready,
            busy: Duration::ZERO,
            tile_time: [Duration::ZERO; 2],
            encoded: [0, 0],
            // Two digits, a channel's capacity: the widest `wait` a line
            // draws (#475).
            waiting: 32,
            latency: None,
            period: None,
        };
        let mut compute = ComputeHistory::new();
        compute.record(
            ComputeSnapshot {
                cpu: CpuUnitSnapshot {
                    threads: 8,
                    in_use: [0, 0],
                    capacity: 10,
                    encoded: [0, 0],
                    compress: None,
                },
                gpus: (0..gpus).map(gpu).collect(),
            },
            Instant::now(),
        );
        compute.set_governor(governor);
        let mut terminal = Terminal::new(TestBackend::new(width, 70)).unwrap();
        terminal
            .draw(|frame| {
                render_ui(
                    frame,
                    &TelemetrySnapshot::default(),
                    &NetworkHistory::new(12),
                    &SceneryHistory::new(12),
                    &DiskHistory::new(12),
                    &LaneHistory::new(),
                    "bing",
                    Duration::ZERO,
                    &CacheConfig::default(),
                    &PrefetchStatusSnapshot::default(),
                    &AircraftPositionStatus::default(),
                    None,
                    None,
                    None,
                    None,
                    &[],
                    None,
                    PrefetchLaneConfig {
                        generation_timeout: Duration::from_secs(10),
                    },
                    None,
                    SymbolSet::Plain,
                    None,
                    &compute,
                );
            })
            .unwrap();
        let buf = terminal.backend().buffer().clone();
        (0..buf.area.height)
            .map(|y| {
                (0..buf.area.width)
                    .map(|x| buf[(x, y)].symbol().to_string())
                    .collect::<String>()
            })
            .collect()
    }

    fn row_of(rows: &[String], title: &str) -> usize {
        rows.iter()
            .position(|r| r.contains(title))
            .unwrap_or_else(|| panic!("no {title} row"))
    }

    /// The pane sits between Scenery System and Input / Output, its height
    /// the units' lines plus two; the panes above it do not move.
    #[test]
    fn the_processors_pane_is_its_units_plus_two_lines_between_scenery_and_io() {
        for gpus in 0..3 {
            let rows = screen(gpus, None);
            let (scenery, compute, io) = (
                row_of(&rows, "Scenery System"),
                row_of(&rows, " Processors "),
                row_of(&rows, "Input / Output"),
            );
            assert!(scenery < compute, "{gpus} gpus");
            assert_eq!(io - compute, gpus + 1 + 2, "{gpus} gpus");
            assert_eq!(compute - scenery, 9, "Scenery System keeps its height");
            assert_eq!(scenery, 3 + 5 + 4, "panes above are unmoved");
            assert!(rows[compute + 1].contains("CPU"), "{}", rows[compute + 1]);
        }
    }

    /// With a governor and the CPU alone, the pane grows to the column's two
    /// lines; the panes above stay put (#475).
    #[test]
    fn a_governor_makes_the_processors_pane_two_lines_tall() {
        use xearthlayer::prefetch::governor::{GovernorReading, GovernorStatus};
        let rows = screen(
            0,
            Some(GovernorReading {
                name: "frame rate",
                status: GovernorStatus::waiting(),
            }),
        );
        let (scenery, compute, io) = (
            row_of(&rows, "Scenery System"),
            row_of(&rows, " Processors "),
            row_of(&rows, "Input / Output"),
        );
        assert_eq!(io - compute, 2 + 2);
        assert_eq!(compute - scenery, 9);
        assert!(
            rows[compute + 1].contains("Frame Rate Governor"),
            "{}",
            rows[compute + 1]
        );
    }

    /// At 140 columns, about a 1440 pixel window, the governor column
    /// starts in the same column as the Caches pane's third tier, as the
    /// Scenery System pane's third column does.
    #[test]
    fn the_governor_column_lines_up_with_the_third_column_of_the_caches() {
        use xearthlayer::prefetch::governor::{GovernorReading, GovernorStatus};
        let rows = screen_at(
            140,
            1,
            Some(GovernorReading {
                name: "frame rate",
                status: GovernorStatus::waiting(),
            }),
        );
        let col = |row: &String, pattern: &str| {
            row.find(pattern)
                .map(|byte| row[..byte].chars().count())
                .unwrap_or_else(|| panic!("no {pattern} in {row}"))
        };
        let processors = row_of(&rows, " Processors ");
        let caches = row_of(&rows, " Caches ");
        let light = col(&rows[processors + 1], "●");
        let chunks = col(&rows[caches + 1], "Chunks");
        assert_eq!(
            light,
            chunks,
            "{}\n{}",
            rows[processors + 1],
            rows[caches + 1]
        );
    }

    /// While the governor limits prefetch the Prefetch line reads
    /// `Throttled (frame rate)`; waiting, it does not (#475).
    #[test]
    fn a_limiting_governor_throttles_the_prefetch_line() {
        use xearthlayer::prefetch::governor::{GovernorLight, GovernorReading, GovernorStatus};
        let limiting = GovernorReading {
            name: "frame rate",
            status: GovernorStatus {
                light: GovernorLight::Yellow,
                active: true,
                limit: Some(20.0),
                share: Some(0.25),
                note: None,
            },
        };
        let rows = screen(0, Some(limiting));
        let prefetch = row_of(&rows, "Prefetch:");
        assert!(
            rows[prefetch].contains("Throttled (frame rate)"),
            "{}",
            rows[prefetch]
        );
        let waiting = GovernorReading {
            name: "frame rate",
            status: GovernorStatus::waiting(),
        };
        let rows = screen(0, Some(waiting));
        assert!(!rows[row_of(&rows, "Prefetch:")].contains("Throttled"));
    }

    /// At 110 columns the third column would cut the unit lines, so the
    /// governor column starts just past the longest: every unit line whole,
    /// a two-digit `wait N` included, with a space before the governor's
    /// light, with three GPUs whose names fill the widest name column and a
    /// governor at its maximum (#475, Ruling 42).
    #[test]
    fn at_110_columns_the_governor_column_leaves_the_unit_lines_whole() {
        use xearthlayer::prefetch::governor::{GovernorLight, GovernorReading, GovernorStatus};
        let at_maximum = GovernorReading {
            name: "frame rate",
            status: GovernorStatus {
                light: GovernorLight::Red,
                active: true,
                limit: Some(8.0),
                share: Some(0.10),
                note: None,
            },
        };
        let rows = screen(3, Some(at_maximum));
        let compute = row_of(&rows, " Processors ");
        // The governor's column starts right after the longest unit line
        // (82 columns from column 1), its light one cell inside.
        let light = rows[compute + 1]
            .chars()
            .position(|c| c == '●')
            .expect("the governor's light");
        assert_eq!(light, 1 + 82 + 1, "{}", rows[compute + 1]);
        for (i, row) in rows[compute + 1..=compute + 4].iter().enumerate() {
            let units: String = row.chars().skip(1).take(light - 1).collect();
            let wait = if i == 0 { "wait 0" } else { "wait 32" };
            assert!(units.trim_end().ends_with(wait), "{row}");
            assert_eq!(row.chars().nth(light - 1), Some(' '), "a gap: {row}");
        }
        assert!(
            rows[compute + 1].contains("Frame Rate Governor"),
            "{}",
            rows[compute + 1]
        );
        assert!(
            rows[compute + 2].contains("active, limiting 10%"),
            "{}",
            rows[compute + 2]
        );
    }
}
