//! Processors pane (#475): one line per unit XEarthLayer encodes on. The CPU
//! line always (it decodes every tile, and with `ispc` it is the only
//! line), then each GPU XEarthLayer selected and started this session, in
//! `gpu.devices` order; never the GPU X-Plane renders with
//! (`gpu.xplane_device`, or the one assumed) unless `gpu.devices` names it,
//! nor any other adapter. A GPU that failed keeps its line, in red, with the
//! reason, and says the CPU takes its tiles only when no GPU is left; a GPU
//! whose start trial runs says so.
//!
//! Each working line: a meter split by lane (demand, prefetch), its
//! percentage, a sparkline of twelve one-second cells, tiles encoded per
//! second by lane (`dem`, `pre`), and `wait`, the tiles routed to the unit
//! and not yet taken. The CPU's load is its CPU permits in use over both
//! lanes' permits, borrowed ones included, averaged over the second; a
//! GPU's is the share of the second with tiles in flight, split by lane by
//! tile time. A CPU tile is built under the permit its task already holds,
//! so the CPU's `wait` is always 0.
//!
//! With a prefetch governor (#475) a column shows its traffic light, its
//! title (`Frame Rate Governor`) and what it is doing (`waiting for
//! X-Plane`, `active, open`, `active, limiting 25%`, the last in the default
//! colour); never the frame rate, which the Status pane shows. The column
//! starts where the third column of the Scenery System and Caches panes
//! does; when that would cut a unit line it starts just past the longest
//! one, and when even that leaves it less than [`GOVERNOR_COLUMN`] it is
//! pinned to the right edge and a wider line is cut at the column.

use std::time::{Duration, Instant};

use ratatui::{
    buffer::Buffer,
    layout::{Constraint, Layout, Rect},
    style::{Color, Style},
    text::{Line, Span},
    widgets::{Paragraph, Widget},
};
use xearthlayer::dds::compute::{ComputeSnapshot, GpuUnitState};
use xearthlayer::prefetch::governor::{GovernorLight, GovernorReading};

use super::primitives::SparklineHistory;
use crate::ui::symbols::{self, SymbolSet};

const LABEL: Color = Color::DarkGray;
/// The demand lane's part of a meter.
const DEMAND: Color = Color::Green;
/// The prefetch lane's part, as the Prefetch pane draws its lane.
const PREFETCH: Color = Color::Cyan;
const METER_WIDTH: usize = 10;
/// Cells in a unit's sparkline, one per [`PERIOD`], as the Prefetch pane's.
pub const SPARKLINE_WIDTH: usize = 12;
/// What one cell, and one rate, covers.
const PERIOD: Duration = Duration::from_secs(1);
/// The name column's least width: the CPU's `32 thr` and most GPU names.
const NAME_CHARS: usize = 11;
/// Characters of a GPU's name on its line, and the name column's greatest
/// width (final review, Ruling 42): the width the scheduler fits names into
/// (`system::pane_names`), so a name is never cut here. At 16 a unit line
/// with a two-digit `wait` is 82 columns, so at 110 the governor column
/// starts just past it rather than in the third column.
const MAX_NAME_CHARS: usize = xearthlayer::system::PANE_NAME_CHARS;
/// The governor column's least width (#475, Ruling 42): its longest line,
/// `    active, limiting 100%` (25), and one column to spare. The header,
/// ` <light> Frame Rate Governor`, is 23. Both open with a space, as the
/// unit lines and the Caches pane's tiers do, so the column's text starts
/// one cell inside its edge as theirs does.
pub const GOVERNOR_COLUMN: u16 = 26;
/// The governor column's lines: its light and name, then what it does.
pub const GOVERNOR_LINES: u16 = 2;

/// What a line shows.
#[derive(Debug, Clone, PartialEq)]
pub enum UnitState {
    Working,
    /// A GPU whose start trial runs.
    Starting,
    /// A GPU that failed this session, for this reason.
    Failed(String),
}

/// One unit's line.
#[derive(Debug, Clone, PartialEq)]
pub struct UnitLine {
    /// `CPU`, `GPU 1`, ...
    pub label: String,
    /// The CPU's threads, a GPU's name as the scheduler made it.
    pub detail: String,
    pub state: UnitState,
    /// Share of the unit's capacity in use, by lane: demand, prefetch.
    pub load: [f64; 2],
    /// Tiles encoded per second, by lane.
    pub rates: [f64; 2],
    /// Tiles routed to the unit and not yet taken.
    pub waiting: usize,
}

fn state_of(state: &GpuUnitState) -> UnitState {
    match state {
        GpuUnitState::Ready => UnitState::Working,
        GpuUnitState::Starting => UnitState::Starting,
        GpuUnitState::Failed(reason) => UnitState::Failed(reason.clone()),
    }
}

/// The CPU's load now, by lane: permits in use over both lanes' permits.
fn cpu_share(snapshot: &ComputeSnapshot) -> [f64; 2] {
    let capacity = snapshot.cpu.capacity.max(1) as f64;
    snapshot
        .cpu
        .in_use
        .map(|in_use| (in_use as f64 / capacity).min(1.0))
}

/// The lines for the `window` between `start` and `end`, the CPU's load
/// being `cpu_load` (averaged by the caller). A GPU's load is its busy time
/// in the window, split by the lanes' tile time in it (or in the session,
/// when no tile finished in the window); rates are tiles per second.
pub fn unit_lines(
    start: &ComputeSnapshot,
    end: &ComputeSnapshot,
    window: Duration,
    cpu_load: [f64; 2],
) -> Vec<UnitLine> {
    let secs = window.as_secs_f64().max(f64::EPSILON);
    let rate = |now: u64, then: u64| now.saturating_sub(then) as f64 / secs;
    let mut lines = vec![UnitLine {
        label: "CPU".to_string(),
        detail: format!("{} thr", end.cpu.threads),
        state: UnitState::Working,
        load: cpu_load,
        rates: [0, 1].map(|lane| rate(end.cpu.encoded[lane], start.cpu.encoded[lane])),
        waiting: 0,
    }];
    for (i, now) in end.gpus.iter().enumerate() {
        let then = start.gpus.get(i);
        let busy = now
            .busy
            .saturating_sub(then.map_or(Duration::ZERO, |t| t.busy));
        let total = (busy.as_secs_f64() / secs).min(1.0);
        let in_window = [0, 1].map(|lane| {
            now.tile_time[lane]
                .saturating_sub(then.map_or(Duration::ZERO, |t| t.tile_time[lane]))
                .as_secs_f64()
        });
        let in_session = [0, 1].map(|lane| now.tile_time[lane].as_secs_f64());
        let demand_share = [in_window, in_session]
            .into_iter()
            .find(|t| t[0] + t[1] > 0.0)
            // 1.0 only before the GPU's first finished tile: no tile time
            // to split by, so its busy time reads as demand.
            .map_or(1.0, |t| t[0] / (t[0] + t[1]));
        lines.push(UnitLine {
            label: format!("GPU {}", i + 1),
            detail: now.name.clone(),
            state: state_of(&now.state),
            load: [total * demand_share, total * (1.0 - demand_share)],
            rates: [0, 1].map(|lane| rate(now.encoded[lane], then.map_or(0, |t| t.encoded[lane]))),
            waiting: now.waiting,
        });
    }
    lines
}

/// The pane's state across ticks: one window a second, its lines, and a
/// sparkline per unit.
#[derive(Debug, Default)]
pub struct ComputeHistory {
    /// When the open window began, and the snapshot then.
    window: Option<(Instant, ComputeSnapshot)>,
    /// The CPU's load summed over the window's ticks, by lane.
    cpu_sum: [f64; 2],
    cpu_samples: u32,
    lines: Vec<UnitLine>,
    sparks: Vec<SparklineHistory>,
    /// The prefetch governor, when the session runs one.
    governor: Option<GovernorReading>,
}

impl ComputeHistory {
    pub fn new() -> Self {
        Self::default()
    }

    /// Records the units at `now`. A snapshot a full second or more after
    /// the window began closes it: its rates and loads become the lines,
    /// and each unit's load its next sparkline cell. In between, only the
    /// GPUs' states and waiting tiles change.
    pub fn record(&mut self, snapshot: ComputeSnapshot, now: Instant) {
        let cpu = cpu_share(&snapshot);
        self.cpu_sum[0] += cpu[0];
        self.cpu_sum[1] += cpu[1];
        self.cpu_samples += 1;
        match self.window.take() {
            None => {
                self.lines = unit_lines(&snapshot, &snapshot, PERIOD, cpu);
                self.window = Some((now, snapshot));
            }
            Some((since, start)) if now.duration_since(since) >= PERIOD => {
                let samples = f64::from(self.cpu_samples.max(1));
                let mean = self.cpu_sum.map(|sum| sum / samples);
                self.lines = unit_lines(&start, &snapshot, now.duration_since(since), mean);
                self.sparks
                    .resize_with(self.lines.len(), || SparklineHistory::new(SPARKLINE_WIDTH));
                for (spark, line) in self.sparks.iter_mut().zip(&self.lines) {
                    spark.push(line.load[0] + line.load[1]);
                }
                self.cpu_sum = [0.0; 2];
                self.cpu_samples = 0;
                self.window = Some((now, snapshot));
            }
            Some(window) => {
                for (line, gpu) in self.lines.iter_mut().skip(1).zip(&snapshot.gpus) {
                    line.state = state_of(&gpu.state);
                    line.waiting = gpu.waiting;
                }
                self.window = Some(window);
            }
        }
    }

    pub fn lines(&self) -> &[UnitLine] {
        &self.lines
    }

    /// The prefetch governor now, read every tick (#475); `None` without
    /// one, and then the pane draws no column.
    pub fn set_governor(&mut self, reading: Option<GovernorReading>) {
        self.governor = reading;
    }

    pub fn governor(&self) -> Option<&GovernorReading> {
        self.governor.as_ref()
    }

    /// The governor's name while it limits prefetch (its light yellow or
    /// red): the Prefetch line's `Throttled (frame rate)`.
    pub fn throttled_by(&self) -> Option<&'static str> {
        self.governor
            .as_ref()
            .filter(|reading| {
                matches!(
                    reading.status.light,
                    GovernorLight::Yellow | GovernorLight::Red
                )
            })
            .map(|reading| reading.name)
    }

    /// Lines the pane draws: the CPU's before the first snapshot, and the
    /// governor column's two with a governor.
    pub fn line_count(&self) -> u16 {
        let column = if self.governor.is_some() {
            usize::from(GOVERNOR_LINES)
        } else {
            0
        };
        u16::try_from(self.lines.len().max(1).max(column)).unwrap_or(u16::MAX)
    }

    /// GPUs shown failed, for the Status pane's Encoding line.
    pub fn failed_gpus(&self) -> usize {
        self.lines
            .iter()
            .filter(|l| matches!(l.state, UnitState::Failed(_)))
            .count()
    }

    /// Unit `unit`'s sparkline, [`SPARKLINE_WIDTH`] wide, scaled against a
    /// full unit, padded on the left while its history is short.
    pub fn sparkline(&self, unit: usize) -> String {
        let values = self
            .sparks
            .get(unit)
            .map_or(&[][..], SparklineHistory::values);
        if values.is_empty() {
            return " ".repeat(SPARKLINE_WIDTH);
        }
        let drawn = SparklineHistory::render_sparkline_with_max(values, 1.0);
        let padding = SPARKLINE_WIDTH.saturating_sub(drawn.chars().count());
        format!("{}{drawn}", " ".repeat(padding))
    }
}

/// One unit's line, `spark` its sparkline, its name in a column
/// `name_width` wide; `gpus_left` while any GPU works or starts.
fn unit_line(line: &UnitLine, spark: String, name_width: usize, gpus_left: bool) -> Line<'static> {
    let head = format!(
        " {:<6} {:<width$}",
        line.label,
        line.detail,
        width = name_width + 1
    );
    let styled = |text: String, colour: Color| Span::styled(text, Style::default().fg(colour));
    match &line.state {
        UnitState::Starting => Line::from(vec![
            styled(head, LABEL),
            styled("starting: measuring this GPU".to_string(), LABEL),
        ]),
        UnitState::Failed(reason) => {
            // Ruling 29: the CPU takes this GPU's tiles only when no other
            // GPU works; while one does, the line says no more than why.
            let text = if gpus_left {
                format!("failed: {reason}")
            } else {
                format!("failed: {reason}, tiles on CPU")
            };
            Line::from(vec![styled(head, Color::Red), styled(text, Color::Red)])
        }
        UnitState::Working => {
            let total = (line.load[0] + line.load[1]).clamp(0.0, 1.0);
            let cells = (total * METER_WIDTH as f64).round() as usize;
            let demand =
                ((line.load[0].clamp(0.0, 1.0) * METER_WIDTH as f64).round() as usize).min(cells);
            Line::from(vec![
                styled(head, LABEL),
                styled("█".repeat(demand), DEMAND),
                styled("▓".repeat(cells - demand), PREFETCH),
                styled("░".repeat(METER_WIDTH - cells), LABEL),
                styled(
                    format!(" {:>3}%", (total * 100.0).round() as u64),
                    Color::White,
                ),
                styled(format!(" {spark}"), PREFETCH),
                styled(
                    format!(
                        "  dem {:>2.0}/s  pre {:>2.0}/s  wait {}",
                        line.rates[0], line.rates[1], line.waiting
                    ),
                    LABEL,
                ),
            ])
        }
    }
}

/// The governor's light, two columns wide in either symbol set.
fn light(light: GovernorLight, set: SymbolSet) -> Span<'static> {
    let (emoji, colour) = match light {
        GovernorLight::Grey => (symbols::LIGHT_GREY, LABEL),
        GovernorLight::Green => (symbols::LIGHT_GREEN, Color::Green),
        GovernorLight::Yellow => (symbols::LIGHT_YELLOW, Color::Yellow),
        GovernorLight::Red => (symbols::LIGHT_RED, Color::Red),
    };
    match set {
        SymbolSet::Emoji => Span::raw(emoji),
        SymbolSet::Plain => Span::styled("● ", Style::default().fg(colour)),
    }
}

/// The governor's title from its name: `frame rate` is `Frame Rate
/// Governor`, so the title says what it governs on.
fn governor_title(name: &str) -> String {
    let words: Vec<String> = name
        .split_whitespace()
        .map(|word| {
            let mut chars = word.chars();
            chars.next().map_or_else(String::new, |first| {
                first.to_uppercase().chain(chars).collect()
            })
        })
        .collect();
    format!("{} Governor", words.join(" "))
}

/// The governor column: its light and title, then what it is doing, in the
/// default colour while it limits (the one figure that matters then).
/// Never the frame rate, which the Status pane shows.
fn governor_lines(reading: &GovernorReading, set: SymbolSet) -> Vec<Line<'static>> {
    let label = Style::default().fg(LABEL);
    let summary = match reading.status.light {
        GovernorLight::Yellow | GovernorLight::Red => Style::default(),
        GovernorLight::Grey | GovernorLight::Green => label,
    };
    vec![
        Line::from(vec![
            Span::raw(" "),
            light(reading.status.light, set),
            Span::styled(format!(" {}", governor_title(reading.name)), label),
        ]),
        Line::from(Span::styled(
            format!("    {}", reading.status.summary()),
            summary,
        )),
    ]
}

/// The pane's lines.
pub struct ComputeWidget<'a> {
    history: &'a ComputeHistory,
    symbols: SymbolSet,
}

impl<'a> ComputeWidget<'a> {
    pub fn new(history: &'a ComputeHistory) -> Self {
        Self {
            history,
            symbols: SymbolSet::default(),
        }
    }

    /// Draw the governor's light as an emoji or a plain mark.
    pub fn with_symbols(mut self, symbols: SymbolSet) -> Self {
        self.symbols = symbols;
        self
    }
}

/// Where the governor column starts in `area`, the longest unit line being
/// `widest`: the third column, as the Scenery System and Caches panes split
/// theirs; else right after the longest line (the column's leading space
/// is the gap); never closer to the right edge than [`GOVERNOR_COLUMN`].
fn governor_x(area: Rect, widest: u16) -> u16 {
    let [_, _, third] = Layout::horizontal([Constraint::Ratio(1, 3); 3]).areas(area);
    let past_units = area.x.saturating_add(widest);
    third
        .x
        .max(past_units)
        .min(area.right().saturating_sub(GOVERNOR_COLUMN))
        .max(area.x)
}

impl Widget for ComputeWidget<'_> {
    fn render(self, area: Rect, buf: &mut Buffer) {
        let lines = self.unit_lines();
        let units = match self.history.governor() {
            Some(reading) => {
                let widest = lines.iter().map(Line::width).max().unwrap_or(0);
                let x = governor_x(area, u16::try_from(widest).unwrap_or(u16::MAX));
                let column = Rect {
                    x,
                    width: area.right() - x,
                    ..area
                };
                Paragraph::new(governor_lines(reading, self.symbols)).render(column, buf);
                Rect {
                    width: x - area.x,
                    ..area
                }
            }
            None => area,
        };
        Paragraph::new(lines).render(units, buf);
    }
}

impl ComputeWidget<'_> {
    /// One line per unit, its name column as wide as the longest name.
    fn unit_lines(&self) -> Vec<Line<'static>> {
        let lines = self.history.lines();
        let name_width = lines
            .iter()
            .map(|line| line.detail.chars().count())
            .max()
            .unwrap_or(0)
            .clamp(NAME_CHARS, MAX_NAME_CHARS);
        let gpus_left = lines
            .iter()
            .skip(1)
            .any(|line| !matches!(line.state, UnitState::Failed(_)));
        lines
            .iter()
            .enumerate()
            .map(|(unit, line)| {
                unit_line(line, self.history.sparkline(unit), name_width, gpus_left)
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use xearthlayer::dds::compute::{CpuUnitSnapshot, GpuUnitSnapshot};

    fn ms(n: u64) -> Duration {
        Duration::from_millis(n)
    }

    fn snapshot(
        cpu_encoded: [u64; 2],
        in_use: [usize; 2],
        gpus: Vec<GpuUnitSnapshot>,
    ) -> ComputeSnapshot {
        ComputeSnapshot {
            cpu: CpuUnitSnapshot {
                threads: 32,
                in_use,
                capacity: 40,
                encoded: cpu_encoded,
                compress: None,
            },
            gpus,
        }
    }

    fn gpu(
        name: &str,
        state: GpuUnitState,
        busy: u64,
        tile: [u64; 2],
        encoded: [u64; 2],
        waiting: usize,
    ) -> GpuUnitSnapshot {
        GpuUnitSnapshot {
            name: name.to_string(),
            state,
            busy: ms(busy),
            tile_time: tile.map(ms),
            encoded,
            waiting,
            latency: None,
            period: None,
        }
    }

    fn rows(history: &ComputeHistory) -> (Buffer, Vec<String>) {
        let area = Rect::new(0, 0, 100, history.line_count());
        let mut buf = Buffer::empty(area);
        ComputeWidget::new(history).render(area, &mut buf);
        let rows = (0..area.height)
            .map(|y| {
                (0..area.width)
                    .map(|x| buf[(x, y)].symbol().to_string())
                    .collect::<String>()
                    .trim_end()
                    .to_string()
            })
            .collect();
        (buf, rows)
    }

    use xearthlayer::prefetch::governor::{GovernorLight, GovernorReading, GovernorStatus};

    fn reading(light: GovernorLight, share: Option<f64>) -> GovernorReading {
        GovernorReading {
            name: "frame rate",
            status: GovernorStatus {
                light,
                active: light != GovernorLight::Grey,
                limit: share.map(|s| s * 80.0),
                share,
                note: (light == GovernorLight::Grey).then(|| "waiting for X-Plane".to_string()),
            },
        }
    }

    fn rows_with(history: &ComputeHistory, symbols: SymbolSet) -> (Buffer, Vec<String>) {
        rows_at(history, symbols, 120)
    }

    fn rows_at(history: &ComputeHistory, symbols: SymbolSet, width: u16) -> (Buffer, Vec<String>) {
        let area = Rect::new(0, 0, width, history.line_count());
        let mut buf = Buffer::empty(area);
        ComputeWidget::new(history)
            .with_symbols(symbols)
            .render(area, &mut buf);
        let rows = (0..area.height)
            .map(|y| {
                (0..area.width)
                    .map(|x| buf[(x, y)].symbol().to_string())
                    .collect::<String>()
                    .trim_end()
                    .to_string()
            })
            .collect();
        (buf, rows)
    }

    /// A row from column `col` on (cells, not bytes: `░` is three bytes).
    fn from_col(row: &str, col: usize) -> String {
        row.chars().skip(col).collect()
    }

    /// The column of the first `pattern` in a row, in cells.
    fn col_of(row: &str, pattern: &str) -> Option<usize> {
        row.find(pattern).map(|byte| row[..byte].chars().count())
    }

    /// Where the third column of a pane `width` wide starts, as the Scenery
    /// System and Caches panes split theirs.
    fn third_column(width: u16) -> u16 {
        let [_, _, third] =
            Layout::horizontal([Constraint::Ratio(1, 3); 3]).areas(Rect::new(0, 0, width, 1));
        third.x
    }

    /// With a governor the pane draws its column in the third column of
    /// the panes above and below: the light and its title, then what it is
    /// doing; two lines even with the CPU alone. No frame rate: the Status
    /// pane shows it (#475).
    #[test]
    fn a_governor_draws_its_column_in_the_third_column() {
        let mut history = ComputeHistory::new();
        history.record(snapshot([0, 0], [0, 0], vec![]), Instant::now());
        assert_eq!(history.line_count(), 1);
        history.set_governor(Some(reading(GovernorLight::Yellow, Some(0.25))));
        assert_eq!(history.line_count(), GOVERNOR_LINES);
        let (buf, rows) = rows_with(&history, SymbolSet::Plain);
        let column = usize::from(third_column(120));
        // The plain light is two columns, as an emoji is: "●" and a space.
        // One cell inside the column's edge, as the units and the Caches
        // pane's tiers start.
        assert_eq!(
            from_col(&rows[0], column),
            " ●  Frame Rate Governor",
            "{}",
            rows[0]
        );
        assert_eq!(
            from_col(&rows[1], column),
            "    active, limiting 25%",
            "{}",
            rows[1]
        );
        assert_eq!(
            buf[(third_column(120) + 1, 0)].fg,
            Color::Yellow,
            "the light, coloured"
        );
        assert!(!rows.iter().any(|r| r.contains("fps")));
        assert!(rows[0].starts_with(" CPU"), "the units keep their place");
        assert_eq!(history.throttled_by(), Some("frame rate"));
    }

    /// At 150 columns the column still starts where the third column does.
    #[test]
    fn the_governor_column_follows_the_thirds_at_any_width() {
        let mut history = ComputeHistory::new();
        history.record(snapshot([0, 0], [0, 0], vec![]), Instant::now());
        history.set_governor(Some(reading(GovernorLight::Green, None)));
        let (_, rows) = rows_at(&history, SymbolSet::Plain, 150);
        let column = usize::from(third_column(150));
        assert!(from_col(&rows[0], column).starts_with(" ● "), "{}", rows[0]);
    }

    /// When the third column would cut a unit line, the governor moves right
    /// just past the longest line; never further than its own width allows
    /// from the right edge, where it was before.
    #[test]
    fn the_governor_column_never_cuts_a_unit_line_it_can_avoid() {
        let mut history = ComputeHistory::new();
        let name = "R".repeat(MAX_NAME_CHARS);
        let gpus = vec![gpu(&name, GpuUnitState::Ready, 0, [0, 0], [0, 0], 12)];
        history.record(snapshot([0, 0], [0, 0], gpus), Instant::now());
        history.set_governor(Some(reading(GovernorLight::Green, None)));
        let (_, rows) = rows_at(&history, SymbolSet::Plain, 110);
        let unit = col_of(&rows[1], "wait 12").expect("the GPU line is whole") + "wait 12".len();
        assert!(unit < usize::from(110 - GOVERNOR_COLUMN), "{}", rows[1]);
        let column = col_of(&rows[0], "●").expect("the light");
        assert_eq!(
            column,
            unit + 1,
            "one space past the longest line: {}",
            rows[1]
        );
        assert!(column > usize::from(third_column(110)));
        // Too narrow even for that: pinned to the right edge, as before.
        let (_, rows) = rows_at(&history, SymbolSet::Plain, 90);
        assert_eq!(
            col_of(&rows[0], "●"),
            Some(usize::from(90 - GOVERNOR_COLUMN) + 1)
        );
    }

    /// Each light in either symbol set: the plain mark coloured grey, green,
    /// yellow, red; an emoji in its own colour.
    #[test]
    fn the_light_follows_the_symbol_set() {
        let mut history = ComputeHistory::new();
        let column = third_column(120) + 1;
        for (light, colour, emoji) in [
            (GovernorLight::Grey, Color::DarkGray, "⚪"),
            (GovernorLight::Green, Color::Green, "🟢"),
            (GovernorLight::Yellow, Color::Yellow, "🟡"),
            (GovernorLight::Red, Color::Red, "🔴"),
        ] {
            let share = matches!(light, GovernorLight::Yellow | GovernorLight::Red).then_some(0.1);
            history.set_governor(Some(reading(light, share)));
            let (buf, _) = rows_with(&history, SymbolSet::Plain);
            assert_eq!(buf[(column, 0)].fg, colour, "{light:?}");
            // The summary stands out only while it limits.
            let summary = if share.is_some() {
                Color::Reset
            } else {
                Color::DarkGray
            };
            assert_eq!(buf[(column + 3, 1)].fg, summary, "{light:?}");
            let (_, rows) = rows_with(&history, SymbolSet::Emoji);
            assert!(rows[0].contains(emoji), "{light:?}: {}", rows[0]);
            // The light alone says whether prefetch is throttled: green is
            // active and never throttles.
            let throttled =
                matches!(light, GovernorLight::Yellow | GovernorLight::Red).then_some("frame rate");
            assert_eq!(history.throttled_by(), throttled, "{light:?}");
        }
        history.set_governor(Some(reading(GovernorLight::Grey, None)));
        let (_, rows) = rows_with(&history, SymbolSet::Plain);
        assert!(rows[1].ends_with("waiting for X-Plane"), "{}", rows[1]);
        assert_eq!(history.throttled_by(), None, "waiting, not limiting");
    }

    /// The title is the governor's own name, each word capitalised.
    #[test]
    fn the_title_names_what_the_governor_governs_on() {
        assert_eq!(governor_title("frame rate"), "Frame Rate Governor");
        assert_eq!(governor_title("thermal"), "Thermal Governor");
    }

    /// Without a governor nothing is drawn for one.
    #[test]
    fn no_governor_no_column() {
        let mut history = ComputeHistory::new();
        history.record(snapshot([0, 0], [0, 0], vec![]), Instant::now());
        let (_, rows) = rows_with(&history, SymbolSet::Plain);
        assert!(!rows.iter().any(|r| r.contains("Governor")));
        assert_eq!(history.throttled_by(), None);
    }

    /// With `ispc` the CPU is the only line.
    #[test]
    fn with_no_gpu_the_cpu_is_the_only_line() {
        let start = snapshot([0, 0], [0, 0], vec![]);
        let end = snapshot([12, 3], [16, 4], vec![]);
        let lines = unit_lines(&start, &end, PERIOD, [0.4, 0.1]);
        assert_eq!(lines.len(), 1);
        assert_eq!(
            (lines[0].label.as_str(), lines[0].detail.as_str()),
            ("CPU", "32 thr")
        );
        assert_eq!(lines[0].rates, [12.0, 3.0]);
        assert_eq!(lines[0].load, [0.4, 0.1]);
        assert_eq!(lines[0].waiting, 0);
    }

    /// A GPU busy 700 ms of the second, three quarters of its tile time on
    /// demand: 52.5% demand, 17.5% prefetch; its rates by lane.
    #[test]
    fn a_working_gpu_shows_its_load_split_by_lane_and_its_rates() {
        let start = snapshot(
            [0, 0],
            [0, 0],
            vec![gpu(
                "Radeon 890M",
                GpuUnitState::Ready,
                0,
                [0, 0],
                [0, 0],
                0,
            )],
        );
        let end = snapshot(
            [0, 0],
            [0, 0],
            vec![gpu(
                "Radeon 890M",
                GpuUnitState::Ready,
                700,
                [300, 100],
                [28, 64],
                1,
            )],
        );
        let lines = unit_lines(&start, &end, PERIOD, [0.0, 0.0]);
        let line = &lines[1];
        assert_eq!(
            (line.label.as_str(), line.detail.as_str()),
            ("GPU 1", "Radeon 890M")
        );
        assert!(
            (line.load[0] - 0.525).abs() < 1e-9 && (line.load[1] - 0.175).abs() < 1e-9,
            "{:?}",
            line.load
        );
        assert_eq!(line.rates, [28.0, 64.0]);
        assert_eq!(line.waiting, 1);
    }

    /// A failed GPU keeps its line, in red, with the reason; a starting GPU
    /// says so.
    #[test]
    fn a_failed_gpu_keeps_its_line_in_red_and_a_starting_one_says_so() {
        let mut history = ComputeHistory::new();
        history.record(
            snapshot(
                [0, 0],
                [0, 0],
                vec![
                    gpu(
                        "RTX 5070",
                        GpuUnitState::Failed("device lost (Unknown)".to_string()),
                        0,
                        [0, 0],
                        [0, 0],
                        0,
                    ),
                    gpu("Radeon 890M", GpuUnitState::Starting, 0, [0, 0], [0, 0], 0),
                ],
            ),
            Instant::now(),
        );
        let (buf, rows) = rows(&history);
        assert_eq!(rows.len(), 3);
        assert!(rows[0].starts_with(" CPU    32 thr"), "{}", rows[0]);
        assert_eq!(rows[1], " GPU 1  RTX 5070    failed: device lost (Unknown)");
        assert_eq!(buf[(1, 1)].fg, Color::Red);
        assert_eq!(rows[2], " GPU 2  Radeon 890M starting: measuring this GPU");
        assert_eq!(history.failed_gpus(), 1);
    }

    /// With no GPU left the failed lines say the CPU encodes; the name
    /// column widens for a long name (final review).
    #[test]
    fn with_every_gpu_failed_the_lines_say_the_cpu_encodes() {
        let mut history = ComputeHistory::new();
        let failed = |name: &str| {
            gpu(
                name,
                GpuUnitState::Failed("device lost (Unknown)".to_string()),
                0,
                [0, 0],
                [0, 0],
                0,
            )
        };
        history.record(
            snapshot(
                [0, 0],
                [0, 0],
                vec![failed("RTX 4090 01:00.0"), failed("RTX 4090 02:00.0")],
            ),
            Instant::now(),
        );
        let (_, rows) = rows(&history);
        assert_eq!(
            rows[1],
            " GPU 1  RTX 4090 01:00.0 failed: device lost (Unknown), tiles on CPU"
        );
        assert!(
            rows[0].starts_with(&format!(" CPU    {:<17}░", "32 thr")),
            "the CPU's line in the wider column: {}",
            rows[0]
        );
    }

    #[test]
    fn a_working_line_reads_as_the_spec_draws_it() {
        let t0 = Instant::now();
        let mut history = ComputeHistory::new();
        history.record(snapshot([0, 0], [16, 4], vec![]), t0);
        history.record(snapshot([12, 0], [16, 4], vec![]), t0 + PERIOD);
        let (buf, rows) = rows(&history);
        assert!(
            rows[0].starts_with(" CPU    32 thr      ████▓░░░░░  50% "),
            "{}",
            rows[0]
        );
        assert!(
            rows[0].ends_with("dem 12/s  pre  0/s  wait 0"),
            "{}",
            rows[0]
        );
        assert_eq!(buf[(20, 0)].fg, DEMAND);
        assert_eq!(buf[(24, 0)].fg, PREFETCH);
    }

    /// A window closes once a second: rates and loads change then, and each
    /// unit gains a sparkline cell; a GPU's state changes at once.
    #[test]
    fn the_history_closes_a_window_each_second() {
        let t0 = Instant::now();
        let ready = |busy, encoded| {
            vec![gpu(
                "Radeon 890M",
                GpuUnitState::Ready,
                busy,
                [busy, 0],
                encoded,
                0,
            )]
        };
        let mut history = ComputeHistory::new();
        history.record(snapshot([0, 0], [0, 0], ready(0, [0, 0])), t0);
        assert_eq!(history.sparkline(1), " ".repeat(SPARKLINE_WIDTH));
        history.record(snapshot([0, 0], [0, 0], ready(400, [10, 0])), t0 + ms(500));
        assert_eq!(history.lines()[1].rates, [0.0, 0.0], "not a second yet");
        let failed = vec![gpu(
            "Radeon 890M",
            GpuUnitState::Failed("x".to_string()),
            400,
            [400, 0],
            [10, 0],
            0,
        )];
        history.record(snapshot([0, 0], [0, 0], failed), t0 + ms(600));
        assert_eq!(
            history.lines()[1].state,
            UnitState::Failed("x".to_string()),
            "at once"
        );
        history.record(snapshot([0, 0], [0, 0], ready(1000, [20, 0])), t0 + PERIOD);
        assert_eq!(history.lines()[1].rates, [20.0, 0.0]);
        assert_eq!(history.lines()[1].load, [1.0, 0.0]);
        assert_eq!(history.sparkline(1).trim_start().chars().count(), 1);
    }

    fn near(a: f64, b: f64) -> bool {
        (a - b).abs() < 1e-9
    }

    /// Rates and loads are differences between the two snapshots, not totals.
    #[test]
    fn rates_and_loads_are_differences_from_a_non_zero_start() {
        let start = snapshot(
            [10, 5],
            [0, 0],
            vec![gpu(
                "Radeon 890M",
                GpuUnitState::Ready,
                200,
                [100, 100],
                [5, 5],
                0,
            )],
        );
        let end = snapshot(
            [22, 8],
            [0, 0],
            vec![gpu(
                "Radeon 890M",
                GpuUnitState::Ready,
                900,
                [400, 200],
                [33, 69],
                0,
            )],
        );
        let lines = unit_lines(&start, &end, PERIOD, [0.0, 0.0]);
        assert_eq!(lines[0].rates, [12.0, 3.0]);
        assert_eq!(lines[1].rates, [28.0, 64.0]);
        // Busy 700 ms; tile time in the window 300 and 100 ms.
        assert!(
            near(lines[1].load[0], 0.525) && near(lines[1].load[1], 0.175),
            "{:?}",
            lines[1].load
        );
    }

    /// The second window's rates and load come from the second window alone.
    #[test]
    fn the_second_window_is_measured_from_the_first() {
        let t0 = Instant::now();
        let ready = |busy, tile: [u64; 2], enc| {
            vec![gpu("Radeon 890M", GpuUnitState::Ready, busy, tile, enc, 0)]
        };
        let mut history = ComputeHistory::new();
        history.record(snapshot([0, 0], [0, 0], ready(0, [0, 0], [0, 0])), t0);
        history.record(
            snapshot([10, 5], [0, 0], ready(800, [800, 0], [10, 0])),
            t0 + PERIOD,
        );
        history.record(
            snapshot([22, 8], [0, 0], ready(1100, [900, 200], [38, 64])),
            t0 + PERIOD * 2,
        );
        let lines = history.lines();
        assert_eq!(lines[0].rates, [12.0, 3.0]);
        assert_eq!(lines[1].rates, [28.0, 64.0]);
        // Busy 300 ms, tile time 100 and 200 ms in the window.
        assert!(
            near(lines[1].load[0], 0.1) && near(lines[1].load[1], 0.2),
            "{:?}",
            lines[1].load
        );
    }

    /// The CPU's load is the mean of the window's ticks, and a closed window
    /// leaves nothing behind for the next.
    #[test]
    fn the_cpu_load_is_the_mean_of_the_window_and_resets() {
        let t0 = Instant::now();
        let mut history = ComputeHistory::new();
        history.record(snapshot([0, 0], [0, 0], vec![]), t0);
        history.record(snapshot([0, 0], [32, 0], vec![]), t0 + PERIOD);
        assert!(
            near(history.lines()[0].load[0], 0.4),
            "{:?}",
            history.lines()[0].load
        );
        history.record(snapshot([0, 0], [8, 0], vec![]), t0 + PERIOD * 2);
        assert!(
            near(history.lines()[0].load[0], 0.2),
            "{:?}",
            history.lines()[0].load
        );
    }

    /// With no tile finished in the window the session's tile time splits
    /// the load; with none ever finished, the load reads as demand.
    #[test]
    fn a_gpu_with_no_tile_in_the_window_splits_by_the_session_and_by_default_as_demand() {
        let start = snapshot(
            [0, 0],
            [0, 0],
            vec![gpu("A", GpuUnitState::Ready, 100, [300, 100], [4, 4], 0)],
        );
        let end = snapshot(
            [0, 0],
            [0, 0],
            vec![gpu("A", GpuUnitState::Ready, 600, [300, 100], [4, 4], 0)],
        );
        let line = &unit_lines(&start, &end, PERIOD, [0.0; 2])[1];
        assert!(
            near(line.load[0], 0.375) && near(line.load[1], 0.125),
            "{:?}",
            line.load
        );

        let start = snapshot(
            [0, 0],
            [0, 0],
            vec![gpu("A", GpuUnitState::Ready, 0, [0, 0], [0, 0], 0)],
        );
        let end = snapshot(
            [0, 0],
            [0, 0],
            vec![gpu("A", GpuUnitState::Ready, 500, [0, 0], [0, 0], 0)],
        );
        let line = &unit_lines(&start, &end, PERIOD, [0.0; 2])[1];
        assert!(
            near(line.load[0], 0.5) && near(line.load[1], 0.0),
            "{:?}",
            line.load
        );
    }
}
