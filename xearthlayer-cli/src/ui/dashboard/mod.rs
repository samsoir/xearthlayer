//! Main TUI dashboard for XEarthLayer.
//!
//! Displays real-time pipeline status, network throughput, cache utilization,
//! and error rates.
//!
//! # Module Structure
//!
//! - `state` - State enums and data structs (no rendering dependencies)
//! - `render` - Main layout orchestration
//! - `render_loading` - Loading state rendering
//! - `render_sections` - Shared layout helpers
//! - `utils` - Formatting and non-TUI output

mod render;
mod render_loading;
mod render_sections;
pub mod state;
pub mod utils;

use std::io::{self, Stdout};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use crossterm::{
    event::{self, Event, KeyCode, KeyEventKind},
    execute,
    terminal::{disable_raw_mode, enable_raw_mode, EnterAlternateScreen, LeaveAlternateScreen},
};
use ratatui::{backend::CrosstermBackend, Terminal};
use xearthlayer::aircraft_position::web_api::SharedSimState;
use xearthlayer::aircraft_position::{AircraftPositionProvider, SharedAircraftPosition};
use xearthlayer::dds::compute::ComputeSnapshot;
use xearthlayer::dds::gpu_health::SharedGpuHealth;
use xearthlayer::metrics::TelemetrySnapshot;
use xearthlayer::prefetch::SharedPrefetchStatus;
use xearthlayer::provider::ProtocolReader;
use xearthlayer::runtime::{SharedRuntimeHealth, SharedTileProgressTracker};
use xearthlayer::update::UpdateInfo;

use crate::ui::symbols::{self, SymbolSet, SystemTerminal};
use crate::ui::widgets::{
    CacheConfig, ComputeHistory, DiskHistory, FeatureStatus, LaneHistory, NetworkHistory,
    SceneryHistory,
};

// Re-export public types from state module
pub use state::{
    DashboardConfig, DashboardEvent, DashboardState, LoadingPhase, LoadingProgress,
    PrefetchLaneConfig, PrewarmProgress, QUIT_CONFIRM_TIMEOUT, SPINNER_FRAMES,
};

// Re-export utility functions
pub use utils::{print_session_summary, print_simple_status};

/// The main dashboard UI.
pub struct Dashboard {
    terminal: Terminal<CrosstermBackend<Stdout>>,
    config: DashboardConfig,
    network_history: NetworkHistory,
    /// History for scenery system sparklines (new v0.3.0 layout).
    scenery_history: SceneryHistory,
    /// The compute units, one window a second (#475).
    compute: ComputeHistory,
    /// History for disk I/O sparklines (new v0.3.0 layout).
    disk_history: DiskHistory,
    /// Prefetch lane utilization, one cell per second, for its sparkline.
    lane_history: LaneHistory,
    shutdown: Arc<AtomicBool>,
    start_time: Instant,
    last_draw: Instant,
    /// Current state of the dashboard (Loading or Running).
    state: DashboardState,
    /// Spinner frame index for loading animations.
    spinner_frame: usize,
    /// Optional prefetch status for display.
    prefetch_status: Option<Arc<SharedPrefetchStatus>>,
    /// Optional runtime health for display.
    runtime_health: Option<SharedRuntimeHealth>,
    /// Quit confirmation state - Some(timestamp) when awaiting confirmation.
    quit_confirmation: Option<Instant>,
    /// Background prewarm status (None = no prewarm, Some = prewarm in progress or complete).
    prewarm_status: Option<PrewarmProgress>,
    /// Aircraft position provider from APT module.
    aircraft_position: Option<SharedAircraftPosition>,
    /// Tile progress tracker for active tile generation display.
    tile_progress_tracker: Option<SharedTileProgressTracker>,
    /// Update information when a newer version is available.
    update_info: Option<UpdateInfo>,
    /// Key features' state for the Status pane, known once services start.
    feature_status: Option<FeatureStatus>,
    /// X-Plane sim state from the Web API, for the live frame rate.
    sim_state: Option<SharedSimState>,
    /// The GPU encoder's health, read every tick for the encoder line
    /// (#420); `None` with a CPU encoder.
    gpu_health: Option<SharedGpuHealth>,
    /// Which protocol the imagery hosts speak, read every tick for the
    /// Provider line; `None` until services start.
    imagery_protocol: Option<ProtocolReader>,
    /// Emoji or plain marks on the Status pane, resolved once at start.
    symbols: SymbolSet,
}

impl Dashboard {
    /// Create a new dashboard with a specific initial state.
    pub fn with_state(
        config: DashboardConfig,
        shutdown: Arc<AtomicBool>,
        state: DashboardState,
    ) -> io::Result<Self> {
        enable_raw_mode()?;
        let mut stdout = io::stdout();
        execute!(stdout, EnterAlternateScreen)?;
        // Resolved on the alternate screen, which the clear below wipes, so
        // the width probe's glyph is never seen.
        let (symbols, reason) = symbols::resolve(config.symbols, &mut SystemTerminal);
        tracing::info!(?symbols, reason, "Status pane symbols");
        let backend = CrosstermBackend::new(stdout);
        let mut terminal = Terminal::new(backend)?;
        terminal.clear()?;

        let now = Instant::now();
        Ok(Self {
            terminal,
            config,
            network_history: NetworkHistory::new(60), // 60 samples for sparkline
            scenery_history: SceneryHistory::new(12), // 12 samples for scenery sparklines
            compute: ComputeHistory::new(),
            disk_history: DiskHistory::new(12), // 12 samples for disk I/O sparkline
            lane_history: LaneHistory::new(),
            shutdown,
            start_time: now,
            last_draw: now,
            state,
            spinner_frame: 0,
            prefetch_status: None,
            runtime_health: None,
            quit_confirmation: None,
            prewarm_status: None,
            aircraft_position: None,
            tile_progress_tracker: None,
            update_info: None,
            feature_status: None,
            sim_state: None,
            gpu_health: None,
            imagery_protocol: None,
            symbols,
        })
    }

    /// Set the prefetch status source for display.
    pub fn with_prefetch_status(mut self, status: Arc<SharedPrefetchStatus>) -> Self {
        self.prefetch_status = Some(status);
        self
    }

    /// Set the runtime health source for display.
    pub fn with_runtime_health(mut self, health: SharedRuntimeHealth) -> Self {
        self.runtime_health = Some(health);
        self
    }

    /// Set the aircraft position provider from APT module.
    pub fn with_aircraft_position(mut self, apt: SharedAircraftPosition) -> Self {
        self.aircraft_position = Some(apt);
        self
    }

    /// Set the tile progress tracker for active tile display.
    pub fn with_tile_progress_tracker(mut self, tracker: SharedTileProgressTracker) -> Self {
        self.tile_progress_tracker = Some(tracker);
        self
    }

    /// Set the sim state source for the Status pane's frame rate.
    pub fn with_sim_state(mut self, sim_state: SharedSimState) -> Self {
        self.sim_state = Some(sim_state);
        self
    }

    /// Set the GPU encoder's health, read on every tick so the Status pane
    /// shows a GPU that failed during the session (#420).
    pub fn with_gpu_health(mut self, health: SharedGpuHealth) -> Self {
        self.gpu_health = Some(health);
        self
    }

    /// Read the imagery hosts' protocol every tick for the Provider line.
    pub fn with_imagery_protocol(mut self, reader: ProtocolReader) -> Self {
        self.imagery_protocol = Some(reader);
        self
    }

    /// Set the key features' state shown in the Status pane.
    pub fn set_feature_status(&mut self, status: FeatureStatus) {
        self.feature_status = Some(status);
    }

    /// Set update information for footer display.
    pub fn set_update_info(&mut self, info: UpdateInfo) {
        self.update_info = Some(info);
    }

    /// Transition to the Running state.
    pub fn transition_to_running(&mut self) {
        self.state = DashboardState::Running;
        self.start_time = Instant::now(); // Reset uptime for running phase
    }

    /// Update loading progress.
    pub fn update_loading_progress(&mut self, progress: LoadingProgress) {
        self.state = DashboardState::Loading(progress);
    }

    /// Update prewarm progress (runs in background during Running state).
    pub fn update_prewarm_progress(&mut self, progress: PrewarmProgress) {
        self.prewarm_status = Some(progress);
    }

    /// Clear prewarm status (called when prewarm completes).
    pub fn clear_prewarm_status(&mut self) {
        self.prewarm_status = None;
    }

    /// Get current prewarm status.
    pub fn prewarm_status(&self) -> Option<&PrewarmProgress> {
        self.prewarm_status.as_ref()
    }

    /// Restore terminal to normal state.
    pub fn restore(&mut self) -> io::Result<()> {
        disable_raw_mode()?;
        execute!(self.terminal.backend_mut(), LeaveAlternateScreen)?;
        self.terminal.show_cursor()?;
        Ok(())
    }

    /// Draw the dashboard with the given telemetry snapshot.
    pub fn draw(&mut self, snapshot: &TelemetrySnapshot) -> io::Result<()> {
        // Calculate time since last draw for instantaneous rate calculation
        let now = Instant::now();
        let sample_interval = now.duration_since(self.last_draw).as_secs_f64();
        self.last_draw = now;

        // Update network history with instantaneous throughput
        self.network_history
            .update(snapshot.bytes_downloaded, sample_interval);

        // Update scenery history for new layout sparklines
        self.scenery_history.update(snapshot, sample_interval);

        // Update disk history (both reads and writes for I/O tracking)
        self.disk_history.update(
            snapshot.chunk_disk_bytes_written + snapshot.dds_disk_bytes_written,
            snapshot.chunk_disk_bytes_read + snapshot.dds_disk_bytes_read,
            sample_interval,
        );

        // Record the prefetch lane's utilization for its sparkline
        self.lane_history.record(
            render::lane_view(snapshot, self.config.prefetch_lane.group),
            now,
        );

        let uptime = self.start_time.elapsed();
        let cache_config = CacheConfig {
            memory_max_bytes: self.config.memory_cache_max,
            dds_disk_max_bytes: self.config.dds_disk_cache_max,
            chunk_disk_max_bytes: self.config.chunk_disk_cache_max,
            disk_caching: self.config.disk_caching,
        };

        // Get prefetch status if available
        let prefetch_snapshot = self
            .prefetch_status
            .as_ref()
            .map(|s| s.snapshot())
            .unwrap_or_default();

        // Get control plane health if available
        let control_plane_snapshot = self.runtime_health.as_ref().map(|h| h.snapshot());

        // Clone histories for use in closure
        let scenery_history = self.scenery_history.clone();
        let disk_history = self.disk_history.clone();
        let provider_name = render::provider_label(
            &self.config.provider_name,
            self.imagery_protocol
                .as_ref()
                .and_then(ProtocolReader::current),
        );

        // Calculate confirmation remaining time for display
        let confirmation_remaining = self.confirmation_remaining();

        // Clone update info for rendering
        let update_info = self.update_info.as_ref();

        // Clone prewarm status for rendering and advance spinner if active
        let prewarm_status = self.prewarm_status.clone();
        let prewarm_spinner = if prewarm_status.is_some() {
            self.spinner_frame = (self.spinner_frame + 1) % SPINNER_FRAMES.len();
            Some(SPINNER_FRAMES[self.spinner_frame])
        } else {
            None
        };

        // Get aircraft position status from APT module
        let aircraft_position_status = self
            .aircraft_position
            .as_ref()
            .map(|apt| apt.status())
            .unwrap_or_default();

        // Get tile progress snapshot for active tile display
        let tile_progress_entries = self
            .tile_progress_tracker
            .as_ref()
            .map(|t| t.snapshot())
            .unwrap_or_default();

        let sim = self
            .sim_state
            .as_ref()
            .and_then(|s| s.read().ok().map(|guard| *guard));
        let frame_rate =
            render::displayed_frame_rate(aircraft_position_status.telemetry_status, sim.as_ref());
        let gpu_health = self.gpu_health.as_ref().map(SharedGpuHealth::health);
        let feature_status = self
            .feature_status
            .as_ref()
            .map(|status| status.with_gpu_health(gpu_health.as_ref()));

        self.terminal.draw(|frame| {
            render::render_ui(
                frame,
                snapshot,
                &self.network_history,
                &scenery_history,
                &disk_history,
                &self.lane_history,
                &provider_name,
                uptime,
                &cache_config,
                &prefetch_snapshot,
                &aircraft_position_status,
                control_plane_snapshot.as_ref(),
                confirmation_remaining,
                prewarm_status.as_ref(),
                prewarm_spinner,
                &tile_progress_entries,
                update_info,
                self.config.prefetch_lane,
                feature_status.as_deref(),
                self.symbols,
                frame_rate,
                &self.compute,
            );
        })?;

        Ok(())
    }

    /// Records the compute units, read from the service every tick (#475).
    pub fn record_compute(&mut self, snapshot: Option<ComputeSnapshot>, now: Instant) {
        if let Some(snapshot) = snapshot {
            self.compute.record(snapshot, now);
        }
    }

    /// Check for events (non-blocking).
    ///
    /// Implements a confirmation flow for quit to prevent accidental termination:
    /// - First 'q' press: enters confirmation mode (5 second timeout)
    /// - Second 'q' or 'y'/'Y': confirms quit
    /// - 'n'/'N' or Esc: cancels confirmation
    /// - Timeout: auto-cancels after 5 seconds
    pub fn poll_event(&mut self) -> io::Result<Option<DashboardEvent>> {
        // Check shutdown flag first (e.g., Ctrl+C signal)
        let shutdown_flag = self.shutdown.load(Ordering::SeqCst);
        if shutdown_flag {
            tracing::info!("poll_event: shutdown flag is TRUE, returning Quit");
            return Ok(Some(DashboardEvent::Quit));
        }

        // Check for confirmation timeout (auto-cancel)
        if let Some(confirm_time) = self.quit_confirmation {
            if confirm_time.elapsed() > QUIT_CONFIRM_TIMEOUT {
                self.quit_confirmation = None;
            }
        }

        // Poll for keyboard events
        if event::poll(Duration::from_millis(10))? {
            if let Event::Key(key) = event::read()? {
                if key.kind == KeyEventKind::Press {
                    // Handle based on confirmation state
                    if self.quit_confirmation.is_some() {
                        // Currently awaiting confirmation
                        match key.code {
                            // Confirm quit
                            KeyCode::Char('q')
                            | KeyCode::Char('Q')
                            | KeyCode::Char('y')
                            | KeyCode::Char('Y') => {
                                return Ok(Some(DashboardEvent::Quit));
                            }
                            // Cancel confirmation
                            KeyCode::Char('n') | KeyCode::Char('N') | KeyCode::Esc => {
                                self.quit_confirmation = None;
                            }
                            _ => {}
                        }
                    } else {
                        // Not in confirmation mode
                        match key.code {
                            KeyCode::Char('q') | KeyCode::Char('Q') => {
                                // Enter confirmation mode instead of quitting immediately
                                self.quit_confirmation = Some(Instant::now());
                            }
                            KeyCode::Esc => {
                                // Esc also triggers confirmation
                                self.quit_confirmation = Some(Instant::now());
                            }
                            KeyCode::Char('c') | KeyCode::Char('C')
                                if self.prewarm_status.is_some() =>
                            {
                                // Cancel current operation (e.g., pre-warm)
                                return Ok(Some(DashboardEvent::Cancel));
                            }
                            _ => {}
                        }
                    }
                }
            }
        }

        Ok(None)
    }

    /// Returns the remaining time for confirmation timeout, if confirming.
    fn confirmation_remaining(&self) -> Option<Duration> {
        self.quit_confirmation
            .map(|t| QUIT_CONFIRM_TIMEOUT.saturating_sub(t.elapsed()))
    }

    /// Draw the loading state UI.
    pub fn draw_loading(&mut self) -> io::Result<()> {
        // Advance spinner
        self.spinner_frame = (self.spinner_frame + 1) % SPINNER_FRAMES.len();
        let spinner = SPINNER_FRAMES[self.spinner_frame];

        let state = self.state.clone();
        if let DashboardState::Loading(ref progress) = state {
            self.terminal.draw(|frame| {
                render_loading::render_loading_ui(frame, progress, spinner);
            })?;
        }

        Ok(())
    }
}

impl Drop for Dashboard {
    fn drop(&mut self) {
        let _ = self.restore();
    }
}
