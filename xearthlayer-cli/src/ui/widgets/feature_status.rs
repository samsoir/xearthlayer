//! Feature status widget.
//!
//! One line per key feature, each saying what the feature is actually doing
//! this session rather than what the configuration asked for: how tiles
//! are encoded this session (#475), whether night lighting found the
//! X-Plane installation, and which X-World Pro continents XEarthLayer is
//! yielding overlays to. Feature lines lead with an emoji, or with a plain
//! mark where the terminal cannot draw one (see [`crate::ui::symbols`]).

use ratatui::{
    buffer::Buffer,
    layout::Rect,
    style::{Color, Style},
    text::{Line, Span},
    widgets::{Paragraph, Widget},
};
use std::borrow::Cow;
use xearthlayer::dds::compute::ComputeSnapshot;
use xearthlayer::night::NightLighting;
use xearthlayer::service::EncoderBackend;
use xearthlayer::system::{pane_names, CompressorKind, GpuAdapter, GpuKind, PANE_NAME_CHARS};
use xearthlayer::xworld_pro::Detection;

use crate::ui::symbols::{self, SymbolSet};

/// Texture encoding: what the encoder selected (#475).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EncoderStatus {
    /// The ISPC SIMD encoder on the CPU.
    Ispc,
    /// The pure-Rust encoder on the CPU.
    Software,
    /// `gpu` (`auto` false) or `auto`: the GPUs started, whether one is the
    /// GPU X-Plane renders with (#203), and how many failed this session.
    Scheduled {
        auto: bool,
        /// The GPUs' names, the Processors pane's, made once.
        names: Vec<String>,
        /// The first GPU's kind, which colours the `gpu` summary.
        first_kind: Option<GpuKind>,
        shared_with_sim: bool,
        failed: usize,
        /// Why `auto` found no GPU, when it did not.
        note: Option<String>,
    },
}

/// X-World Pro support.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum XworldProStatus {
    /// `packages.xworld_pro` is off, so nothing was looked for.
    SupportOff,
    /// Support is on but `scenery_packs.ini` names no X-World Pro entry.
    NotDetected,
    /// Installed, but no layer is enabled with its folder present.
    NoActiveContinents,
    /// The continents with an active layer, in X-World Pro's own names.
    Active(Vec<&'static str>),
}

impl XworldProStatus {
    /// From `packages.xworld_pro` and the detection preflight contributed,
    /// which it does only while that setting is on.
    pub fn from_detection(enabled: bool, detection: Option<&Detection>) -> Self {
        let Some(detection) = detection.filter(|_| enabled) else {
            return if enabled {
                Self::NotDetected
            } else {
                Self::SupportOff
            };
        };
        if !detection.is_present() {
            return Self::NotDetected;
        }
        let continents: Vec<&'static str> = detection
            .active_continents()
            .into_iter()
            .map(|c| c.label())
            .collect();
        if continents.is_empty() {
            Self::NoActiveContinents
        } else {
            Self::Active(continents)
        }
    }
}

impl EncoderStatus {
    /// What `backend` selected, read once when the dashboard starts. The
    /// GPUs are named as the Processors pane names them, from `compute`, the
    /// compute units' snapshot (Ruling 44: one source for GPU names on the
    /// dashboard, told apart from every GPU of the machine); without one,
    /// by [`pane_names`] among the GPUs started.
    pub fn of(backend: &EncoderBackend, compute: Option<&ComputeSnapshot>) -> Self {
        match backend {
            EncoderBackend::Software => Self::Software,
            EncoderBackend::Ispc => Self::Ispc,
            EncoderBackend::Scheduled { mode, gpus, note } => {
                let names = match compute {
                    Some(snapshot) if snapshot.gpus.len() == gpus.len() => {
                        snapshot.gpus.iter().map(|gpu| gpu.name.clone()).collect()
                    }
                    _ => {
                        let adapters: Vec<GpuAdapter> =
                            gpus.iter().map(|gpu| gpu.adapter.clone()).collect();
                        pane_names(&adapters, &adapters, PANE_NAME_CHARS)
                    }
                };
                Self::Scheduled {
                    auto: *mode == CompressorKind::Auto,
                    names,
                    first_kind: gpus.first().map(|gpu| gpu.adapter.kind),
                    shared_with_sim: gpus.iter().any(|gpu| gpu.warning.is_some()),
                    failed: 0,
                    note: note.clone(),
                }
            }
        }
    }
}

/// Everything the status pane shows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FeatureStatus {
    /// `None` until the service exists: the dashboard is up before the
    /// encoder is built.
    pub encoder: Option<EncoderStatus>,
    pub night: NightLighting,
    pub xworld_pro: XworldProStatus,
    /// How many warnings the startup checks printed before the dashboard
    /// replaced the screen; they are in the log (#326).
    pub startup_warnings: usize,
}

impl FeatureStatus {
    /// Lines the pane draws: one more while there are startup warnings.
    pub fn line_count(&self) -> u16 {
        4 + u16::from(self.startup_warnings > 0)
    }

    /// The status with `failed` GPUs, as the Processors pane shows them this
    /// tick (#475). Borrowed unchanged when that is what it shows already,
    /// so a healthy tick allocates nothing.
    pub fn with_failed_gpus(&self, failed: usize) -> Cow<'_, FeatureStatus> {
        match &self.encoder {
            Some(EncoderStatus::Scheduled { failed: shown, .. }) if *shown != failed => {
                let mut status = self.clone();
                if let Some(EncoderStatus::Scheduled { failed: count, .. }) = &mut status.encoder {
                    *count = failed;
                }
                Cow::Owned(status)
            }
            _ => Cow::Borrowed(self),
        }
    }
}

/// Text of a line whose feature is working.
const TEXT: Color = Color::Gray;
/// Text and mark of a line whose feature is off or absent.
const OFF: Color = Color::DarkGray;
/// Asked for but not working as intended, or working at a cost.
const WARN: Color = Color::Yellow;

/// Widget displaying the feature status lines.
pub struct FeatureStatusWidget<'a> {
    status: &'a FeatureStatus,
    symbols: SymbolSet,
    frame_rate: Option<u16>,
}

impl<'a> FeatureStatusWidget<'a> {
    pub fn new(status: &'a FeatureStatus) -> Self {
        Self {
            status,
            symbols: SymbolSet::default(),
            frame_rate: None,
        }
    }

    /// Emoji or plain marks on the feature lines.
    pub fn with_symbols(mut self, symbols: SymbolSet) -> Self {
        self.symbols = symbols;
        self
    }

    /// X-Plane's current frame rate, or `None` while X-Plane is not
    /// connected or has not reported one. Live, unlike the feature states.
    pub fn with_frame_rate(mut self, frame_rate: Option<u16>) -> Self {
        self.frame_rate = frame_rate;
        self
    }

    /// The feature's emoji, or `plain` where emoji are not drawn.
    fn feature_mark(&self, emoji: &'static str, plain: Mark) -> Mark {
        match self.symbols {
            SymbolSet::Emoji => Mark::emoji(emoji),
            SymbolSet::Plain => plain,
        }
    }

    fn frame_rate_line(&self) -> Line<'static> {
        let Some(fps) = self.frame_rate else {
            return line(
                Mark::CROSS,
                vec![styled("X-Plane frame rate: not connected", OFF)],
            );
        };
        let (mark, colour) = match fps {
            31.. => (Mark::CHECK, Color::Green),
            20..=30 => (Mark::WARNING, WARN),
            _ => (Mark::POOR, Color::Red),
        };
        line(
            mark,
            vec![
                styled("X-Plane frame rate: ", TEXT),
                styled(format!("{fps} fps"), colour),
            ],
        )
    }

    /// `Encoding  ` and what encodes (#475): the warning mark when a GPU is
    /// the one X-Plane renders with or failed this session.
    fn encoder_line(&self) -> Line<'static> {
        let mut spans = vec![styled("Encoding  ", TEXT)];
        let mark = match &self.status.encoder {
            None => {
                spans.push(styled("not started", OFF));
                Mark::CROSS
            }
            Some(EncoderStatus::Software) => {
                spans.push(styled("software", Color::Red));
                self.feature_mark(symbols::ENGINE, Mark::CHECK)
            }
            Some(EncoderStatus::Ispc) => {
                spans.push(styled("ispc", Color::LightBlue));
                self.feature_mark(symbols::ENGINE, Mark::CHECK)
            }
            Some(EncoderStatus::Scheduled {
                auto,
                names,
                first_kind,
                shared_with_sim,
                failed,
                note,
            }) => {
                let (summary, colour) = if *auto {
                    let mut summary = match names.len() {
                        0 => "auto: CPU".to_string(),
                        1 => "auto: CPU + 1 GPU".to_string(),
                        n => format!("auto: CPU + {n} GPUs"),
                    };
                    if let (true, Some(note)) = (names.is_empty(), note) {
                        summary.push_str(&format!(" ({})", shortened(note)));
                    }
                    (summary, Color::Green)
                } else {
                    let colour = first_kind.map_or(Color::Green, gpu_colour);
                    let summary = match (names.is_empty(), note) {
                        (false, _) => format!("gpu: {}", names.join(" + ")),
                        (true, Some(note)) => format!("gpu: {}", shortened(note)),
                        (true, None) => "gpu: none".to_string(),
                    };
                    (summary, colour)
                };
                spans.push(styled(summary, colour));
                if *shared_with_sim {
                    spans.push(styled(", ", TEXT));
                    spans.push(styled("shared with X-Plane", WARN));
                }
                let failed = (*failed).min(names.len());
                if let Some(text) = failure_text(failed, names.len()) {
                    spans.push(styled(", ", TEXT));
                    spans.push(styled(text, WARN));
                }
                if *shared_with_sim || failed > 0 {
                    Mark::WARNING
                } else {
                    self.feature_mark(symbols::ENGINE, Mark::CHECK)
                }
            }
        };
        line(mark, spans)
    }

    fn night_line(&self) -> Line<'static> {
        let (mark, text, colour) = match self.status.night {
            NightLighting::Lit => (
                self.feature_mark(symbols::NIGHT_LIT, Mark::CHECK),
                "Night lighting enabled",
                TEXT,
            ),
            NightLighting::Dark => (
                self.feature_mark(symbols::NIGHT_DARK, Mark::WARNING),
                "Night lighting enabled, but X-Plane was not found: lit textures stay dark",
                WARN,
            ),
            NightLighting::Off => (
                self.feature_mark(symbols::NIGHT_DARK, Mark::CROSS),
                "Night lighting disabled",
                OFF,
            ),
        };
        line(mark, vec![styled(text, colour)])
    }

    fn xworld_pro_line(&self) -> Line<'static> {
        let (text, working) = match &self.status.xworld_pro {
            XworldProStatus::Active(continents) => (
                format!("X-World Pro detected: {}", continents.join(", ")),
                true,
            ),
            XworldProStatus::NoActiveContinents => (
                "X-World Pro installed, no layers enabled".to_string(),
                false,
            ),
            XworldProStatus::NotDetected => ("X-World Pro not detected".to_string(), false),
            XworldProStatus::SupportOff => ("X-World Pro support off".to_string(), false),
        };
        let (plain, colour) = if working {
            (Mark::CHECK, TEXT)
        } else {
            (Mark::CROSS, OFF)
        };
        line(
            self.feature_mark(symbols::XWORLD_PRO, plain),
            vec![styled(text, colour)],
        )
    }
}

/// What failed GPUs mean for the line. Tiles go to the units still healthy,
/// so only when none remain does it say they are on the CPU.
fn failure_text(failed: usize, total: usize) -> Option<String> {
    match (failed, total) {
        (0, _) => None,
        (_, 1) => Some("GPU failed, tiles on CPU".to_string()),
        (f, n) if f >= n => Some(format!("all {n} GPUs failed, tiles on CPU")),
        (f, n) => Some(format!("{f} of {n} GPUs failed")),
    }
}

/// Characters of the `auto` note the encoder line shows: the whole note is
/// in the log.
const REASON_CHARS: usize = 40;

/// `reason`, cut to [`REASON_CHARS`] with an ellipsis when longer.
fn shortened(reason: &str) -> Cow<'_, str> {
    if reason.chars().count() <= REASON_CHARS {
        return Cow::Borrowed(reason);
    }
    let kept: String = reason.chars().take(REASON_CHARS - 1).collect();
    Cow::Owned(format!("{kept}…"))
}

/// Integrated and other real GPUs green, discrete yellow, and a software
/// rasteriser posing as a GPU red, like the software encoder.
fn gpu_colour(kind: GpuKind) -> Color {
    match kind {
        GpuKind::Discrete => Color::Yellow,
        GpuKind::Cpu => Color::Red,
        GpuKind::Integrated | GpuKind::Virtual | GpuKind::Other => Color::Green,
    }
}

/// The marker in front of each line. An emoji carries its own colour; a
/// plain mark is coloured by state.
#[derive(Clone, Copy)]
struct Mark {
    glyph: &'static str,
    colour: Option<Color>,
}

impl Mark {
    const CHECK: Self = Self::plain("✓", Color::Green);
    const CROSS: Self = Self::plain("✗", OFF);
    const WARNING: Self = Self::plain("!", WARN);
    /// A frame rate too low to fly smoothly.
    const POOR: Self = Self::plain("●", Color::Red);

    const fn plain(glyph: &'static str, colour: Color) -> Self {
        Self {
            glyph,
            colour: Some(colour),
        }
    }

    fn emoji(glyph: &'static str) -> Self {
        Self {
            glyph,
            colour: None,
        }
    }
}

/// Columns every marker occupies, so text lines up whether it follows an
/// emoji (two columns) or a plain mark (one, padded).
const MARK_COLUMNS: usize = 2;

fn styled(text: impl Into<String>, colour: Color) -> Span<'static> {
    Span::styled(text.into(), Style::default().fg(colour))
}

fn line(mark: Mark, text: Vec<Span<'static>>) -> Line<'static> {
    let glyph = match mark.colour {
        Some(colour) => styled(mark.glyph, colour),
        None => Span::raw(mark.glyph),
    };
    let padding = MARK_COLUMNS.saturating_sub(glyph.width());
    let mut spans = vec![Span::raw("  "), glyph, Span::raw(" ".repeat(padding + 1))];
    spans.extend(text);
    Line::from(spans)
}

impl FeatureStatusWidget<'_> {
    /// Shown only when there were any: the screen they were printed on is gone.
    fn startup_warnings_line(&self) -> Option<Line<'static>> {
        let n = self.status.startup_warnings;
        (n > 0).then(|| {
            let noun = if n == 1 { "warning" } else { "warnings" };
            line(
                Mark::WARNING,
                vec![styled(
                    format!("{n} startup {noun}: see xearthlayer.log"),
                    WARN,
                )],
            )
        })
    }
}

impl Widget for FeatureStatusWidget<'_> {
    fn render(self, area: Rect, buf: &mut Buffer) {
        let mut text = vec![
            self.frame_rate_line(),
            self.encoder_line(),
            self.night_line(),
            self.xworld_pro_line(),
        ];
        text.extend(self.startup_warnings_line());
        Paragraph::new(text).render(area, buf);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::style::Color;
    use xearthlayer::system::GpuKind;
    use xearthlayer::xworld_pro::{Continent, Detection, PackEntry, XwpLayer};

    fn adapter(name: &str, kind: GpuKind) -> GpuAdapter {
        GpuAdapter {
            name: name.to_string(),
            kind,
            backend: "vulkan".to_string(),
            pci_bus: String::new(),
        }
    }

    fn radeon() -> GpuAdapter {
        adapter("AMD Radeon 780M", GpuKind::Integrated)
    }

    fn all_on() -> FeatureStatus {
        FeatureStatus {
            encoder: Some(scheduled_on(false, &[radeon()], false, None)),
            night: NightLighting::Lit,
            xworld_pro: XworldProStatus::Active(vec!["America", "Europe"]),
            startup_warnings: 0,
        }
    }

    #[test]
    fn no_service_yet_reads_as_not_started() {
        let status = FeatureStatus {
            encoder: None,
            ..all_on()
        };
        let (_, lines) = render(&status, SymbolSet::default());
        assert!(
            lines.iter().any(|l| l.contains("not started")),
            "{lines:#?}"
        );
    }

    #[test]
    fn startup_warnings_add_a_line_only_when_there_are_any() {
        let quiet = all_on();
        assert_eq!(quiet.line_count(), 4);
        let widget = FeatureStatusWidget::new(&quiet);
        assert!(widget.startup_warnings_line().is_none());

        let one = FeatureStatus {
            startup_warnings: 1,
            ..all_on()
        };
        assert_eq!(one.line_count(), 5);
        let text: String = FeatureStatusWidget::new(&one)
            .startup_warnings_line()
            .unwrap()
            .spans
            .iter()
            .map(|s| s.content.as_ref())
            .collect();
        assert!(
            text.contains("1 startup warning: see xearthlayer.log"),
            "{text}"
        );

        let two = FeatureStatus {
            startup_warnings: 2,
            ..all_on()
        };
        let text: String = FeatureStatusWidget::new(&two)
            .startup_warnings_line()
            .unwrap()
            .spans
            .iter()
            .map(|s| s.content.as_ref())
            .collect();
        assert!(text.contains("2 startup warnings"), "{text}");
    }

    /// Each row as text, skipping the cell a wide symbol covers so an emoji
    /// reads as written. 100 columns: a narrow terminal's Status pane.
    fn render_with(widget: FeatureStatusWidget<'_>) -> (Buffer, Vec<String>) {
        let area = Rect::new(0, 0, 100, 4);
        let mut buf = Buffer::empty(area);
        widget.render(area, &mut buf);
        let rows = (0..area.height)
            .map(|y| {
                let mut row = String::new();
                let mut x = 0;
                while x < area.width {
                    let symbol = buf[(x, y)].symbol();
                    row.push_str(symbol);
                    x += Span::raw(symbol).width().max(1) as u16;
                }
                row.trim_end().to_string()
            })
            .collect();
        (buf, rows)
    }

    /// Rendered with X-Plane connected at 45 fps.
    fn render(status: &FeatureStatus, symbols: SymbolSet) -> (Buffer, Vec<String>) {
        render_with(
            FeatureStatusWidget::new(status)
                .with_symbols(symbols)
                .with_frame_rate(Some(45)),
        )
    }

    /// Colour of the marker cell at the start of `row`.
    fn marker(buf: &Buffer, row: u16) -> Color {
        buf[(2, row)].fg
    }

    /// Column every line's text starts in: indent, two-column marker, space.
    const TEXT_COLUMN: u16 = 5;

    /// Colour of the first cell of the text after the marker on `row`.
    fn text(buf: &Buffer, row: u16) -> Color {
        buf[(TEXT_COLUMN, row)].fg
    }

    /// Colour of the encoder's summary, after `Encoding  `.
    fn engine(buf: &Buffer) -> Color {
        buf[(TEXT_COLUMN + 10, 1)].fg
    }

    /// Colour of the frame rate value, after "X-Plane frame rate: ".
    fn fps_value(buf: &Buffer) -> Color {
        buf[(TEXT_COLUMN + 20, 0)].fg
    }

    fn layer(continent: Continent, enabled: bool, resolved: bool) -> XwpLayer {
        XwpLayer {
            entry: PackEntry {
                line: 1,
                enabled,
                path: format!(
                    "Custom Scenery/X-World-Pro_{}_10-network/",
                    continent.label()
                ),
            },
            continent,
            layer: "10-network".to_string(),
            dir: std::path::PathBuf::from("/xplane/Custom Scenery"),
            resolved,
        }
    }

    #[test]
    fn x_world_pro_status_follows_the_setting_and_the_detection() {
        assert_eq!(
            XworldProStatus::from_detection(false, None),
            XworldProStatus::SupportOff
        );
        assert_eq!(
            XworldProStatus::from_detection(true, Some(&Detection::default())),
            XworldProStatus::NotDetected
        );

        let disabled = Detection {
            layers: vec![layer(Continent::Europe, false, true)],
            ..Detection::default()
        };
        assert_eq!(
            XworldProStatus::from_detection(true, Some(&disabled)),
            XworldProStatus::NoActiveContinents
        );

        let active = Detection {
            layers: vec![
                layer(Continent::Europe, true, true),
                layer(Continent::America, true, true),
                layer(Continent::Asia, true, false),
            ],
            ..Detection::default()
        };
        assert_eq!(
            XworldProStatus::from_detection(true, Some(&active)),
            XworldProStatus::Active(vec!["America", "Europe"]),
            "only enabled layers whose folder exists count"
        );
    }

    #[test]
    fn working_lines_are_grey_text_not_green() {
        for symbols in [SymbolSet::Emoji, SymbolSet::Plain] {
            let (buf, _) = render(&all_on(), symbols);
            for row in 0..4 {
                assert_eq!(text(&buf, row), Color::Gray, "row {row}, {symbols:?}");
            }
        }
    }

    #[test]
    fn frame_rate_mark_and_value_are_coloured_by_how_smooth_the_sim_is() {
        let status = all_on();
        for (fps, glyph, colour) in [
            (31, "✓", Color::Green),
            (30, "!", Color::Yellow),
            (20, "!", Color::Yellow),
            (19, "●", Color::Red),
        ] {
            let (buf, rows) =
                render_with(FeatureStatusWidget::new(&status).with_frame_rate(Some(fps)));
            assert_eq!(rows[0], format!("  {glyph}  X-Plane frame rate: {fps} fps"));
            assert_eq!(marker(&buf, 0), colour, "{fps} fps marker");
            assert_eq!(fps_value(&buf), colour, "{fps} fps value");
            assert_eq!(text(&buf, 0), Color::Gray, "{fps} fps label");
        }
    }

    #[test]
    fn frame_rate_reads_not_connected_without_x_plane() {
        let status = all_on();
        let (buf, rows) = render_with(FeatureStatusWidget::new(&status).with_frame_rate(None));
        assert_eq!(rows[0], "  ✗  X-Plane frame rate: not connected");
        assert_eq!(marker(&buf, 0), Color::DarkGray);
        assert_eq!(text(&buf, 0), Color::DarkGray);
    }

    fn scheduled(auto: bool, gpus: Vec<GpuAdapter>) -> EncoderStatus {
        scheduled_on(auto, &gpus, false, None)
    }

    /// `gpu` (`auto` false) or `auto` started on `gpus`, each with a
    /// warning when `shared`.
    fn backend_on(
        auto: bool,
        gpus: &[GpuAdapter],
        shared: bool,
        note: Option<String>,
    ) -> EncoderBackend {
        use xearthlayer::dds::gpu_health::SharedGpuHealth;
        use xearthlayer::service::GpuUnitInfo;
        EncoderBackend::Scheduled {
            mode: if auto {
                CompressorKind::Auto
            } else {
                CompressorKind::Gpu
            },
            gpus: gpus
                .iter()
                .map(|adapter| GpuUnitInfo {
                    adapter: adapter.clone(),
                    warning: shared.then(|| "shared".to_string()),
                    health: SharedGpuHealth::new(),
                })
                .collect(),
            note,
        }
    }

    /// [`backend_on`]'s status with no snapshot: the GPUs named by
    /// `pane_names` among themselves.
    fn scheduled_on(
        auto: bool,
        gpus: &[GpuAdapter],
        shared: bool,
        note: Option<String>,
    ) -> EncoderStatus {
        EncoderStatus::of(&backend_on(auto, gpus, shared, note), None)
    }

    #[test]
    fn every_backend_maps_to_its_encoder_line() {
        use xearthlayer::dds::gpu_health::SharedGpuHealth;
        use xearthlayer::service::{EncoderBackend, GpuUnitInfo};
        use xearthlayer::system::CompressorKind;
        assert_eq!(
            EncoderStatus::of(&EncoderBackend::Software, None),
            EncoderStatus::Software
        );
        assert_eq!(
            EncoderStatus::of(&EncoderBackend::Ispc, None),
            EncoderStatus::Ispc
        );
        let backend = |mode, warning: Option<&str>| EncoderBackend::Scheduled {
            mode,
            gpus: vec![GpuUnitInfo {
                adapter: radeon(),
                warning: warning.map(str::to_string),
                health: SharedGpuHealth::new(),
            }],
            note: None,
        };
        assert_eq!(
            EncoderStatus::of(&backend(CompressorKind::Gpu, None), None),
            scheduled(false, vec![radeon()])
        );
        assert_eq!(
            EncoderStatus::of(&backend(CompressorKind::Auto, Some("shared")), None),
            scheduled_on(true, &[radeon()], true, None)
        );
        let cpu_alone = EncoderBackend::Scheduled {
            mode: CompressorKind::Auto,
            gpus: vec![],
            note: Some("no GPU".to_string()),
        };
        assert_eq!(
            EncoderStatus::of(&cpu_alone, None),
            scheduled_on(true, &[], false, Some("no GPU".to_string()))
        );
    }

    /// Any one GPU's warning marks the line, whichever GPU it is on.
    #[test]
    fn a_warning_on_any_gpu_marks_the_line_shared() {
        use xearthlayer::dds::gpu_health::SharedGpuHealth;
        use xearthlayer::service::{EncoderBackend, GpuUnitInfo};
        use xearthlayer::system::CompressorKind;
        let unit = |warning: Option<&str>| GpuUnitInfo {
            adapter: radeon(),
            warning: warning.map(str::to_string),
            health: SharedGpuHealth::new(),
        };
        let backend = EncoderBackend::Scheduled {
            mode: CompressorKind::Auto,
            gpus: vec![unit(None), unit(Some("shared"))],
            note: None,
        };
        let EncoderStatus::Scheduled {
            names,
            shared_with_sim,
            ..
        } = EncoderStatus::of(&backend, None)
        else {
            panic!("scheduled");
        };
        assert_eq!(names.len(), 2);
        assert!(shared_with_sim);
    }

    /// Two GPUs of one model under `gpu` are two names on the Encoding
    /// line, the Processors pane's (Ruling 44). Catches: the line naming
    /// GPUs its own way.
    #[test]
    fn twins_are_two_names_on_the_encoding_line() {
        use xearthlayer::dds::gpu_health::SharedGpuHealth;
        use xearthlayer::service::{EncoderBackend, GpuUnitInfo};
        use xearthlayer::system::CompressorKind;
        let unit = |pci_bus: &str| GpuUnitInfo {
            adapter: GpuAdapter {
                pci_bus: pci_bus.to_string(),
                ..adapter("NVIDIA GeForce RTX 4090", GpuKind::Discrete)
            },
            warning: None,
            health: SharedGpuHealth::new(),
        };
        let backend = EncoderBackend::Scheduled {
            mode: CompressorKind::Gpu,
            gpus: vec![unit("0000:01:00.0"), unit("0000:02:00.0")],
            note: None,
        };
        let status = FeatureStatus {
            encoder: Some(EncoderStatus::of(&backend, None)),
            ..all_on()
        };
        assert_eq!(
            render(&status, SymbolSet::Plain).1[1],
            "  ✓  Encoding  gpu: RTX 4090 01:00 + RTX 4090 02:00"
        );
    }

    /// The Encoding line names the GPUs from the compute units' snapshot,
    /// the Processors pane's names (Ruling 44): XEarthLayer on the RTX 4090
    /// beside X-Plane's twin reads with its address, an APU and an RTX 5090
    /// as the pane reads them. Catches: names made apart from the pane's.
    #[test]
    fn the_encoding_line_reads_the_compute_panes_names() {
        use xearthlayer::dds::compute::{GpuUnitSnapshot, GpuUnitState};
        let at = |name: &str, kind, pci_bus: &str| GpuAdapter {
            pci_bus: pci_bus.to_string(),
            ..adapter(name, kind)
        };
        let line = |units: &[GpuAdapter], machine: &[GpuAdapter]| {
            let snapshot = ComputeSnapshot {
                gpus: pane_names(units, machine, PANE_NAME_CHARS)
                    .into_iter()
                    .map(|name| GpuUnitSnapshot {
                        name,
                        state: GpuUnitState::Ready,
                        busy: Default::default(),
                        tile_time: Default::default(),
                        encoded: [0, 0],
                        waiting: 0,
                        latency: None,
                        period: None,
                    })
                    .collect(),
                ..ComputeSnapshot::default()
            };
            let status = FeatureStatus {
                encoder: Some(EncoderStatus::of(
                    &backend_on(false, units, false, None),
                    Some(&snapshot),
                )),
                ..all_on()
            };
            render(&status, SymbolSet::Plain).1[1].clone()
        };
        let twins = [
            at("NVIDIA GeForce RTX 4090", GpuKind::Discrete, "0000:01:00.0"),
            at("NVIDIA GeForce RTX 4090", GpuKind::Discrete, "0000:02:00.0"),
        ];
        assert_eq!(
            line(&twins[1..], &twins),
            "  ✓  Encoding  gpu: RTX 4090 02:00"
        );
        let apu_and_5090 = [
            at(
                "AMD Ryzen 9 9950X3D 16-Core Processor (RADV RAPHAEL_MENDOCINO)",
                GpuKind::Integrated,
                "0000:7c:00.0",
            ),
            at("NVIDIA GeForce RTX 5090", GpuKind::Discrete, "0000:01:00.0"),
        ];
        assert_eq!(
            line(&apu_and_5090, &apu_and_5090),
            "  ✓  Encoding  gpu: Radeon iGPU + RTX 5090"
        );
    }

    #[test]
    fn everything_on_with_emoji_puts_an_emoji_in_place_of_each_feature_mark() {
        let (_, rows) = render(&all_on(), SymbolSet::Emoji);
        assert_eq!(
            rows,
            vec![
                "  ✓  X-Plane frame rate: 45 fps",
                "  🌐 Encoding  gpu: Radeon 780M",
                "  🌙 Night lighting enabled",
                "  🌍 X-World Pro detected: America, Europe",
            ]
        );
    }

    #[test]
    fn everything_on_with_plain_symbols_reads_as_green_checks() {
        let (buf, rows) = render(&all_on(), SymbolSet::Plain);
        assert_eq!(
            rows,
            vec![
                "  ✓  X-Plane frame rate: 45 fps",
                "  ✓  Encoding  gpu: Radeon 780M",
                "  ✓  Night lighting enabled",
                "  ✓  X-World Pro detected: America, Europe",
            ]
        );
        for row in 0..4 {
            assert_eq!(marker(&buf, row), Color::Green, "marker on row {row}");
        }
    }

    #[test]
    fn text_starts_in_the_same_column_on_every_line_with_either_symbol_set() {
        for symbols in [SymbolSet::Emoji, SymbolSet::Plain] {
            let (buf, _) = render(&all_on(), symbols);
            for (row, first) in [(0, "X"), (1, "E"), (2, "N"), (3, "X")] {
                assert_eq!(buf[(TEXT_COLUMN - 1, row)].symbol(), " ");
                assert_eq!(
                    buf[(TEXT_COLUMN, row)].symbol(),
                    first,
                    "row {row}, {symbols:?}"
                );
            }
        }
    }

    /// The summary is coloured by what does the encoding: ISPC blue, the
    /// software encoder red, a GPU by its kind, `auto` green (#475).
    #[test]
    fn the_encoding_summary_is_coloured_by_what_does_the_encoding() {
        for (encoder, expected, colour) in [
            (EncoderStatus::Software, "Encoding  software", Color::Red),
            (EncoderStatus::Ispc, "Encoding  ispc", Color::LightBlue),
            (
                scheduled(false, vec![radeon()]),
                "Encoding  gpu: Radeon 780M",
                Color::Green,
            ),
            (
                scheduled(
                    false,
                    vec![adapter("NVIDIA GeForce RTX 4080", GpuKind::Discrete)],
                ),
                "Encoding  gpu: RTX 4080",
                Color::Yellow,
            ),
            (
                scheduled(false, vec![adapter("virtio-gpu", GpuKind::Virtual)]),
                "Encoding  gpu: virtio-gpu",
                Color::Green,
            ),
            (
                scheduled(false, vec![adapter("llvmpipe", GpuKind::Cpu)]),
                "Encoding  gpu: llvmpipe",
                Color::Red,
            ),
            (
                scheduled(
                    false,
                    vec![
                        radeon(),
                        adapter("NVIDIA GeForce RTX 5070", GpuKind::Discrete),
                    ],
                ),
                "Encoding  gpu: Radeon 780M + RTX 5070",
                Color::Green,
            ),
            (scheduled(true, vec![]), "Encoding  auto: CPU", Color::Green),
            (
                scheduled(true, vec![radeon()]),
                "Encoding  auto: CPU + 1 GPU",
                Color::Green,
            ),
            (
                scheduled(true, vec![radeon(), adapter("RTX 5070", GpuKind::Discrete)]),
                "Encoding  auto: CPU + 2 GPUs",
                Color::Green,
            ),
        ] {
            let status = FeatureStatus {
                encoder: Some(encoder),
                ..all_on()
            };
            let (buf, rows) = render(&status, SymbolSet::Emoji);
            assert_eq!(rows[1], format!("  🌐 {expected}"));
            assert_eq!(engine(&buf), colour, "{expected}");
            assert_eq!(text(&buf, 1), Color::Gray, "{expected}");
        }
    }

    /// Named as the Processors pane names it: an APU named after its CPU is
    /// its integrated GPU.
    #[test]
    fn the_adapter_is_named_without_the_drivers_additions() {
        let status = FeatureStatus {
            encoder: Some(scheduled(
                false,
                vec![adapter(
                    "AMD Ryzen 9 9950X3D 16-Core Processor (RADV RAPHAEL_MENDOCINO)",
                    GpuKind::Integrated,
                )],
            )),
            ..all_on()
        };
        let (_, rows) = render(&status, SymbolSet::Plain);
        assert_eq!(rows[1], "  ✓  Encoding  gpu: Radeon iGPU");
    }

    #[test]
    fn gpu_encoding_on_the_sims_own_gpu_is_a_warning_with_either_symbol_set() {
        let status = FeatureStatus {
            encoder: Some(scheduled_on(
                false,
                &[GpuAdapter {
                    name: "Apple M2 Max".to_string(),
                    kind: GpuKind::Integrated,
                    backend: "metal".to_string(),
                    pci_bus: String::new(),
                }],
                true,
                None,
            )),
            ..all_on()
        };
        for symbols in [SymbolSet::Emoji, SymbolSet::Plain] {
            let (buf, rows) = render(&status, symbols);
            assert_eq!(
                rows[1],
                "  !  Encoding  gpu: Apple M2 Max, shared with X-Plane"
            );
            assert_eq!(marker(&buf, 1), Color::Yellow);
            assert_eq!(engine(&buf), Color::Green);
            let suffix = rows[1].find("shared").unwrap() as u16;
            assert_eq!(buf[(suffix, 1)].fg, Color::Yellow, "{symbols:?}");
        }
    }

    /// A GPU that failed this session turns the line into a warning saying
    /// how many, and says tiles are on the CPU only when none remain; the reason is on the GPU's own
    /// Processors line (#420, #475).
    #[test]
    fn failed_gpus_make_the_line_a_warning_saying_how_many() {
        let gpus = vec![radeon(), adapter("RTX 5070", GpuKind::Discrete)];
        let status = FeatureStatus {
            encoder: Some(scheduled(true, gpus)),
            ..all_on()
        };
        for (failed, suffix) in [
            (1, "1 of 2 GPUs failed"),
            (2, "all 2 GPUs failed, tiles on CPU"),
        ] {
            let shown = status.with_failed_gpus(failed);
            let (buf, rows) = render(&shown, SymbolSet::Emoji);
            assert_eq!(
                rows[1],
                format!("  !  Encoding  auto: CPU + 2 GPUs, {suffix}")
            );
            assert_eq!(marker(&buf, 1), Color::Yellow);
            assert_eq!(
                FeatureStatus {
                    encoder: status.encoder.clone(),
                    ..shown.into_owned()
                },
                status,
                "only the encoder line changes"
            );
        }
    }

    /// `gpu` mode, and the clamps: failures never exceed the GPUs started.
    #[test]
    fn failure_wording_holds_for_gpu_mode_and_is_clamped() {
        let two = vec![radeon(), adapter("RTX 5070", GpuKind::Discrete)];
        let row = |auto: bool, gpus: Vec<GpuAdapter>, shared: bool, failed: usize| {
            let status = FeatureStatus {
                encoder: Some(scheduled_on(auto, &gpus, shared, None)),
                ..all_on()
            };
            let status = status.with_failed_gpus(failed).into_owned();
            let (buf, rows) = render(&status, SymbolSet::Emoji);
            (rows[1].clone(), marker(&buf, 1))
        };
        let amber = Color::Yellow;
        assert_eq!(
            row(false, two.clone(), false, 1),
            (
                "  !  Encoding  gpu: Radeon 780M + RTX 5070, 1 of 2 GPUs failed".to_string(),
                amber
            )
        );
        assert_eq!(
            row(false, vec![radeon()], false, 1),
            (
                "  !  Encoding  gpu: Radeon 780M, GPU failed, tiles on CPU".to_string(),
                amber
            )
        );
        assert_eq!(
            row(true, two.clone(), false, 9).0,
            "  !  Encoding  auto: CPU + 2 GPUs, all 2 GPUs failed, tiles on CPU"
        );
        assert_eq!(row(true, vec![], false, 3).0, "  🌐 Encoding  auto: CPU");
        assert_eq!(
            row(true, two, true, 1),
            (
                "  !  Encoding  auto: CPU + 2 GPUs, shared with X-Plane, 1 of 2 GPUs failed"
                    .to_string(),
                amber
            )
        );
    }

    /// `gpu` with no GPU (preflight should prevent it) is not left blank.
    #[test]
    fn gpu_mode_with_no_gpu_says_none_or_the_note() {
        let line = |note: Option<&str>| {
            let status = FeatureStatus {
                encoder: Some(scheduled_on(false, &[], false, note.map(str::to_string))),
                ..all_on()
            };
            render(&status, SymbolSet::Emoji).1[1].clone()
        };
        assert_eq!(line(None), "  🌐 Encoding  gpu: none");
        assert_eq!(line(Some("no adapter")), "  🌐 Encoding  gpu: no adapter");
    }

    /// No failure, or a CPU encoder, is the status as it is: a healthy tick
    /// allocates nothing.
    #[test]
    fn no_failure_or_a_cpu_encoder_is_borrowed_as_it_is() {
        let gpu = all_on();
        assert!(matches!(gpu.with_failed_gpus(0), Cow::Borrowed(s) if *s == gpu));
        for encoder in [EncoderStatus::Ispc, EncoderStatus::Software] {
            let cpu = FeatureStatus {
                encoder: Some(encoder),
                ..all_on()
            };
            assert!(matches!(cpu.with_failed_gpus(2), Cow::Borrowed(s) if *s == cpu));
        }
    }

    #[test]
    fn night_lighting_that_found_no_installation_is_a_warning() {
        let status = FeatureStatus {
            night: NightLighting::Dark,
            ..all_on()
        };
        let text_line = "Night lighting enabled, but X-Plane was not found: lit textures stay dark";
        let (buf, rows) = render(&status, SymbolSet::Emoji);
        assert_eq!(rows[2], format!("  🌑 {text_line}"));
        assert_eq!(text(&buf, 2), Color::Yellow);

        let (buf, rows) = render(&status, SymbolSet::Plain);
        assert_eq!(rows[2], format!("  !  {text_line}"));
        assert_eq!(marker(&buf, 2), Color::Yellow);
        assert_eq!(text(&buf, 2), Color::Yellow);
    }

    #[test]
    fn night_lighting_off_reads_disabled() {
        let status = FeatureStatus {
            night: NightLighting::Off,
            ..all_on()
        };
        let (buf, rows) = render(&status, SymbolSet::Emoji);
        assert_eq!(rows[2], "  🌑 Night lighting disabled");
        assert_eq!(text(&buf, 2), Color::DarkGray);

        let (buf, rows) = render(&status, SymbolSet::Plain);
        assert_eq!(rows[2], "  ✗  Night lighting disabled");
        assert_eq!(marker(&buf, 2), Color::DarkGray);
        assert_eq!(text(&buf, 2), Color::DarkGray);
    }

    #[test]
    fn x_world_pro_states_without_active_continents_are_dark_grey() {
        for (xworld_pro, expected) in [
            (XworldProStatus::SupportOff, "X-World Pro support off"),
            (XworldProStatus::NotDetected, "X-World Pro not detected"),
            (
                XworldProStatus::NoActiveContinents,
                "X-World Pro installed, no layers enabled",
            ),
        ] {
            let status = FeatureStatus {
                xworld_pro,
                ..all_on()
            };
            let (buf, rows) = render(&status, SymbolSet::Emoji);
            assert_eq!(rows[3], format!("  🌍 {expected}"));
            assert_eq!(text(&buf, 3), Color::DarkGray);

            let (buf, rows) = render(&status, SymbolSet::Plain);
            assert_eq!(rows[3], format!("  ✗  {expected}"));
            assert_eq!(marker(&buf, 3), Color::DarkGray);
            assert_eq!(text(&buf, 3), Color::DarkGray);
        }
    }
}
