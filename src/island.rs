//! Model, built-in templates and sanitization for the dynamic island overlay.
//!
//! Everything here is pure data (no egui types): [`IslandPrefs`] is persisted
//! inside [`crate::config::Prefs`] and describes the island canvas, its
//! background, the nine absolute-positioned elements and user presets.
//! Coordinates inside the canvas are logical points relative to its top-left
//! corner; the window position is stored separately in physical pixels.

use serde::{Deserialize, Serialize};

/// Window title of the island viewport (used to locate its HWND on Windows).
pub const ISLAND_VIEWPORT_TITLE: &str = "RusTidal Island";
/// Minimum logical canvas size: width must be at least 140, height at least 56.
pub const ISLAND_MIN_CANVAS: [f32; 2] = [140.0, 56.0];
/// Maximum logical canvas size: width at most 1600, height at most 1200.
pub const ISLAND_MAX_CANVAS: [f32; 2] = [1600.0, 1200.0];
/// Maximum number of user saved presets.
pub const ISLAND_MAX_PRESETS: usize = 20;

/// Default canvas size (Horizontal template): 440×88 logical points.
const ISLAND_DEFAULT_CANVAS: [f32; 2] = [440.0, 88.0];

// Sanitization limits from the design spec.
const MIN_FONT_SIZE: f32 = 8.0;
const MAX_FONT_SIZE: f32 = 72.0;
const MAX_RADIUS: f32 = 200.0;
const MAX_THICKNESS: f32 = 8.0;
const MAX_SPACING: f32 = 40.0;
const MIN_ICON_SIZE: f32 = 8.0;
const MAX_ICON_SIZE: f32 = 48.0;
const MIN_LYRICS_LINES: u8 = 1;
const MAX_LYRICS_LINES: u8 = 3;

// Default palette consistent with the app theme (RGBA sRGB, unmultiplied).
/// Translucent dark surface `#0F141E` with alpha 235.
const COLOR_BACKGROUND: [u8; 4] = [0x0F, 0x14, 0x1E, 235];
/// Subtle white hairline border.
const COLOR_BORDER: [u8; 4] = [0xFF, 0xFF, 0xFF, 24];
/// Primary text (`theme::TEXT`).
const COLOR_TEXT: [u8; 4] = [0xF5, 0xF8, 0xFC, 255];
/// Secondary text (`theme::TEXT_SECONDARY`).
const COLOR_TEXT_SECONDARY: [u8; 4] = [0x9A, 0xA9, 0xBF, 255];
/// Brand accent cyan (`theme::ACCENT`) for progress, active lyrics and play.
const COLOR_ACCENT: [u8; 4] = [0x3D, 0xD6, 0xF5, 255];
/// Progress track: faint white over the dark background.
const COLOR_PROGRESS_TRACK: [u8; 4] = [0xFF, 0xFF, 0xFF, 38];
/// Control button surface: faint white.
const COLOR_BUTTON_BG: [u8; 4] = [0xFF, 0xFF, 0xFF, 22];

/// Axis-aligned rectangle in logical canvas points (origin top-left).
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct IslandRect {
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
}

impl IslandRect {
    pub const fn new(x: f32, y: f32, w: f32, h: f32) -> Self {
        Self { x, y, w, h }
    }
}

/// Island background surface: RGBA fill, corner radius and optional border.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct IslandBackground {
    pub color: [u8; 4],
    pub corner_radius: f32,
    pub border_color: [u8; 4],
    pub border_width: f32,
}

impl Default for IslandBackground {
    fn default() -> Self {
        Self {
            color: COLOR_BACKGROUND,
            corner_radius: 28.0,
            border_color: COLOR_BORDER,
            border_width: 1.0,
        }
    }
}

impl IslandBackground {
    fn sanitize(&mut self) {
        let defaults = Self::default();
        self.corner_radius =
            clamp_finite(self.corner_radius, 0.0, MAX_RADIUS, defaults.corner_radius);
        self.border_width =
            clamp_finite(self.border_width, 0.0, MAX_THICKNESS, defaults.border_width);
    }
}

/// Font weight selector for island text.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TextWeight {
    #[default]
    Regular,
    Semibold,
}

/// Horizontal alignment for island text.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TextAlign {
    #[default]
    Left,
    Center,
    Right,
}

/// Time display format for [`TimeElement`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TimeFormat {
    /// Elapsed time only (`m:ss`).
    Elapsed,
    /// Remaining time (`-m:ss`).
    Remaining,
    /// Elapsed and total (`m:ss / m:ss`).
    #[default]
    ElapsedTotal,
}

/// Cover art element.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct CoverElement {
    pub visible: bool,
    pub rect: IslandRect,
    pub corner_radius: f32,
}

impl Default for CoverElement {
    fn default() -> Self {
        Self {
            visible: true,
            rect: IslandRect::new(12.0, 12.0, 64.0, 64.0),
            corner_radius: 14.0,
        }
    }
}

/// Text element used for title, artist and album.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct TextElement {
    pub visible: bool,
    pub rect: IslandRect,
    pub font_size: f32,
    pub weight: TextWeight,
    pub color: [u8; 4],
    pub align: TextAlign,
    pub wrap: bool,
}

impl Default for TextElement {
    fn default() -> Self {
        Self {
            visible: true,
            rect: IslandRect::new(90.0, 12.0, 210.0, 26.0),
            font_size: 16.0,
            weight: TextWeight::Semibold,
            color: COLOR_TEXT,
            align: TextAlign::Left,
            wrap: false,
        }
    }
}

/// Elapsed/remaining time element.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct TimeElement {
    pub visible: bool,
    pub rect: IslandRect,
    pub font_size: f32,
    pub color: [u8; 4],
    pub align: TextAlign,
    pub format: TimeFormat,
}

impl Default for TimeElement {
    fn default() -> Self {
        Self {
            visible: true,
            rect: IslandRect::new(306.0, 62.0, 120.0, 18.0),
            font_size: 11.5,
            color: COLOR_TEXT,
            align: TextAlign::Right,
            format: TimeFormat::ElapsedTotal,
        }
    }
}

/// Rounded progress bar element.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ProgressElement {
    pub visible: bool,
    pub rect: IslandRect,
    pub track_color: [u8; 4],
    pub fill_color: [u8; 4],
    pub radius: f32,
    pub seek_on_click: bool,
}

impl Default for ProgressElement {
    fn default() -> Self {
        Self {
            visible: true,
            rect: IslandRect::new(90.0, 68.0, 210.0, 5.0),
            track_color: COLOR_PROGRESS_TRACK,
            fill_color: COLOR_ACCENT,
            radius: 2.5,
            seek_on_click: true,
        }
    }
}

/// Synchronized lyrics element (active line plus following lines).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct LyricsElement {
    pub visible: bool,
    pub rect: IslandRect,
    pub font_size: f32,
    pub active_color: [u8; 4],
    pub inactive_color: [u8; 4],
    pub align: TextAlign,
    pub max_lines: u8,
    pub weight_active: TextWeight,
}

impl Default for LyricsElement {
    fn default() -> Self {
        Self {
            visible: false,
            rect: IslandRect::new(90.0, 38.0, 210.0, 22.0),
            font_size: 12.0,
            active_color: COLOR_ACCENT,
            inactive_color: COLOR_TEXT_SECONDARY,
            align: TextAlign::Left,
            max_lines: 2,
            weight_active: TextWeight::Semibold,
        }
    }
}

/// Playback controls group (previous, play/pause, next).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ControlsElement {
    pub visible: bool,
    pub rect: IslandRect,
    pub icon_size: f32,
    pub icon_color: [u8; 4],
    pub accent_color: [u8; 4],
    pub button_bg: [u8; 4],
    pub button_radius: f32,
    pub spacing: f32,
}

impl Default for ControlsElement {
    fn default() -> Self {
        Self {
            visible: true,
            rect: IslandRect::new(312.0, 22.0, 116.0, 44.0),
            icon_size: 18.0,
            icon_color: COLOR_TEXT,
            accent_color: COLOR_ACCENT,
            button_bg: COLOR_BUTTON_BG,
            button_radius: 12.0,
            spacing: 4.0,
        }
    }
}

/// Audio quality badge (e.g. `FLAC`, `MAX`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct BadgeElement {
    pub visible: bool,
    pub rect: IslandRect,
    pub font_size: f32,
    pub text_color: [u8; 4],
    pub bg_color: [u8; 4],
    pub radius: f32,
}

impl Default for BadgeElement {
    fn default() -> Self {
        Self {
            visible: false,
            rect: IslandRect::new(306.0, 22.0, 120.0, 22.0),
            font_size: 10.0,
            text_color: COLOR_BACKGROUND,
            bg_color: COLOR_ACCENT,
            radius: 10.0,
        }
    }
}

/// Stable identifier for each freeform island element.
///
/// The serialized order is stable (`ALL` indexes 0..8): Cover, Title, Artist,
/// Album, Time, Progress, Lyrics, Controls, Quality.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum IslandElementKind {
    #[default]
    Cover,
    Title,
    Artist,
    Album,
    Time,
    Progress,
    Lyrics,
    Controls,
    Quality,
}

impl IslandElementKind {
    /// All element kinds in stable order (indices 0..8).
    pub const ALL: [IslandElementKind; 9] = [
        IslandElementKind::Cover,
        IslandElementKind::Title,
        IslandElementKind::Artist,
        IslandElementKind::Album,
        IslandElementKind::Time,
        IslandElementKind::Progress,
        IslandElementKind::Lyrics,
        IslandElementKind::Controls,
        IslandElementKind::Quality,
    ];
}

/// Minimum size per element kind, enforced by sanitization and editing.
fn element_min_size(kind: IslandElementKind) -> [f32; 2] {
    match kind {
        IslandElementKind::Cover => [24.0, 24.0],
        IslandElementKind::Title
        | IslandElementKind::Artist
        | IslandElementKind::Album
        | IslandElementKind::Time => [40.0, 14.0],
        IslandElementKind::Progress => [40.0, 4.0],
        IslandElementKind::Lyrics => [60.0, 16.0],
        IslandElementKind::Controls => [72.0, 20.0],
        IslandElementKind::Quality => [28.0, 14.0],
    }
}

/// All nine island elements, one field per kind.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct IslandElements {
    pub cover: CoverElement,
    pub title: TextElement,
    pub artist: TextElement,
    pub album: TextElement,
    pub time: TimeElement,
    pub progress: ProgressElement,
    pub lyrics: LyricsElement,
    pub controls: ControlsElement,
    pub quality: BadgeElement,
}

impl Default for IslandElements {
    fn default() -> Self {
        Self::template(IslandTemplate::Horizontal)
    }
}

impl IslandElements {
    /// Builds the element layout of a built-in template.
    pub fn template(template: IslandTemplate) -> Self {
        let mut elements = Self {
            cover: CoverElement::default(),
            title: TextElement::default(),
            artist: TextElement {
                rect: IslandRect::new(90.0, 38.0, 210.0, 22.0),
                font_size: 12.5,
                weight: TextWeight::Regular,
                color: COLOR_TEXT_SECONDARY,
                align: TextAlign::Left,
                wrap: false,
                visible: true,
            },
            album: TextElement {
                visible: false,
                rect: IslandRect::new(90.0, 38.0, 210.0, 22.0),
                font_size: 12.5,
                weight: TextWeight::Regular,
                color: COLOR_TEXT_SECONDARY,
                align: TextAlign::Left,
                wrap: false,
            },
            time: TimeElement::default(),
            progress: ProgressElement::default(),
            lyrics: LyricsElement::default(),
            controls: ControlsElement::default(),
            quality: BadgeElement::default(),
        };
        match template {
            IslandTemplate::Horizontal => {}
            IslandTemplate::Vertical => {
                elements.cover = CoverElement {
                    rect: IslandRect::new(70.0, 20.0, 140.0, 140.0),
                    corner_radius: 18.0,
                    ..CoverElement::default()
                };
                elements.title = TextElement {
                    rect: IslandRect::new(20.0, 176.0, 240.0, 28.0),
                    font_size: 17.0,
                    align: TextAlign::Center,
                    ..TextElement::default()
                };
                elements.artist = TextElement {
                    rect: IslandRect::new(20.0, 206.0, 240.0, 22.0),
                    font_size: 12.5,
                    weight: TextWeight::Regular,
                    color: COLOR_TEXT_SECONDARY,
                    align: TextAlign::Center,
                    ..TextElement::default()
                };
                elements.album = TextElement {
                    visible: false,
                    rect: IslandRect::new(20.0, 230.0, 240.0, 22.0),
                    font_size: 12.5,
                    weight: TextWeight::Regular,
                    color: COLOR_TEXT_SECONDARY,
                    align: TextAlign::Center,
                    wrap: false,
                };
                elements.progress = ProgressElement {
                    rect: IslandRect::new(24.0, 242.0, 232.0, 5.0),
                    ..ProgressElement::default()
                };
                elements.time = TimeElement {
                    rect: IslandRect::new(24.0, 252.0, 232.0, 18.0),
                    align: TextAlign::Center,
                    ..TimeElement::default()
                };
                elements.controls = ControlsElement {
                    rect: IslandRect::new(70.0, 282.0, 140.0, 44.0),
                    ..ControlsElement::default()
                };
                elements.lyrics = LyricsElement {
                    visible: true,
                    rect: IslandRect::new(20.0, 338.0, 240.0, 48.0),
                    font_size: 12.5,
                    align: TextAlign::Center,
                    max_lines: 2,
                    ..LyricsElement::default()
                };
                elements.quality = BadgeElement {
                    visible: false,
                    rect: IslandRect::new(170.0, 20.0, 90.0, 22.0),
                    ..BadgeElement::default()
                };
            }
            IslandTemplate::Square => {
                elements.cover = CoverElement {
                    rect: IslandRect::new(16.0, 16.0, 120.0, 120.0),
                    corner_radius: 18.0,
                    ..CoverElement::default()
                };
                elements.title = TextElement {
                    rect: IslandRect::new(152.0, 22.0, 152.0, 26.0),
                    font_size: 16.5,
                    ..TextElement::default()
                };
                elements.artist = TextElement {
                    rect: IslandRect::new(152.0, 50.0, 152.0, 22.0),
                    font_size: 12.5,
                    weight: TextWeight::Regular,
                    color: COLOR_TEXT_SECONDARY,
                    align: TextAlign::Left,
                    ..TextElement::default()
                };
                elements.album = TextElement {
                    visible: false,
                    rect: IslandRect::new(152.0, 72.0, 152.0, 22.0),
                    font_size: 12.5,
                    weight: TextWeight::Regular,
                    color: COLOR_TEXT_SECONDARY,
                    align: TextAlign::Left,
                    wrap: false,
                };
                elements.progress = ProgressElement {
                    rect: IslandRect::new(152.0, 88.0, 152.0, 5.0),
                    ..ProgressElement::default()
                };
                elements.time = TimeElement {
                    rect: IslandRect::new(152.0, 98.0, 152.0, 18.0),
                    ..TimeElement::default()
                };
                elements.controls = ControlsElement {
                    rect: IslandRect::new(152.0, 132.0, 152.0, 44.0),
                    ..ControlsElement::default()
                };
                elements.lyrics = LyricsElement {
                    visible: true,
                    rect: IslandRect::new(16.0, 190.0, 288.0, 112.0),
                    font_size: 13.0,
                    align: TextAlign::Left,
                    max_lines: 3,
                    ..LyricsElement::default()
                };
                elements.quality = BadgeElement {
                    visible: false,
                    rect: IslandRect::new(168.0, 24.0, 100.0, 22.0),
                    ..BadgeElement::default()
                };
            }
        }
        elements
    }

    /// Returns the rectangle of `kind`.
    pub fn rect(&self, kind: IslandElementKind) -> IslandRect {
        match kind {
            IslandElementKind::Cover => self.cover.rect,
            IslandElementKind::Title => self.title.rect,
            IslandElementKind::Artist => self.artist.rect,
            IslandElementKind::Album => self.album.rect,
            IslandElementKind::Time => self.time.rect,
            IslandElementKind::Progress => self.progress.rect,
            IslandElementKind::Lyrics => self.lyrics.rect,
            IslandElementKind::Controls => self.controls.rect,
            IslandElementKind::Quality => self.quality.rect,
        }
    }

    /// Returns a mutable reference to the rectangle of `kind`.
    pub fn rect_mut(&mut self, kind: IslandElementKind) -> &mut IslandRect {
        match kind {
            IslandElementKind::Cover => &mut self.cover.rect,
            IslandElementKind::Title => &mut self.title.rect,
            IslandElementKind::Artist => &mut self.artist.rect,
            IslandElementKind::Album => &mut self.album.rect,
            IslandElementKind::Time => &mut self.time.rect,
            IslandElementKind::Progress => &mut self.progress.rect,
            IslandElementKind::Lyrics => &mut self.lyrics.rect,
            IslandElementKind::Controls => &mut self.controls.rect,
            IslandElementKind::Quality => &mut self.quality.rect,
        }
    }

    /// Returns whether `kind` is visible.
    pub fn visible(&self, kind: IslandElementKind) -> bool {
        match kind {
            IslandElementKind::Cover => self.cover.visible,
            IslandElementKind::Title => self.title.visible,
            IslandElementKind::Artist => self.artist.visible,
            IslandElementKind::Album => self.album.visible,
            IslandElementKind::Time => self.time.visible,
            IslandElementKind::Progress => self.progress.visible,
            IslandElementKind::Lyrics => self.lyrics.visible,
            IslandElementKind::Controls => self.controls.visible,
            IslandElementKind::Quality => self.quality.visible,
        }
    }

    /// Returns a mutable reference to the visibility flag of `kind`.
    pub fn visible_mut(&mut self, kind: IslandElementKind) -> &mut bool {
        match kind {
            IslandElementKind::Cover => &mut self.cover.visible,
            IslandElementKind::Title => &mut self.title.visible,
            IslandElementKind::Artist => &mut self.artist.visible,
            IslandElementKind::Album => &mut self.album.visible,
            IslandElementKind::Time => &mut self.time.visible,
            IslandElementKind::Progress => &mut self.progress.visible,
            IslandElementKind::Lyrics => &mut self.lyrics.visible,
            IslandElementKind::Controls => &mut self.controls.visible,
            IslandElementKind::Quality => &mut self.quality.visible,
        }
    }

    fn sanitize(&mut self, canvas: [f32; 2]) {
        for kind in IslandElementKind::ALL {
            sanitize_rect(self.rect_mut(kind), canvas, element_min_size(kind));
        }
        self.cover.corner_radius = clamp_radius(
            self.cover.corner_radius,
            CoverElement::default().corner_radius,
        );
        for text in [&mut self.title, &mut self.artist, &mut self.album] {
            text.font_size = clamp_font_size(text.font_size, 12.0);
        }
        self.time.font_size = clamp_font_size(self.time.font_size, 11.5);
        self.lyrics.font_size = clamp_font_size(self.lyrics.font_size, 12.0);
        self.lyrics.max_lines = self
            .lyrics
            .max_lines
            .clamp(MIN_LYRICS_LINES, MAX_LYRICS_LINES);
        self.progress.radius = clamp_radius(self.progress.radius, 2.5);
        self.controls.icon_size = clamp_finite(
            self.controls.icon_size,
            MIN_ICON_SIZE,
            MAX_ICON_SIZE,
            ControlsElement::default().icon_size,
        );
        self.controls.button_radius = clamp_radius(self.controls.button_radius, 12.0);
        self.controls.spacing = clamp_finite(
            self.controls.spacing,
            0.0,
            MAX_SPACING,
            ControlsElement::default().spacing,
        );
        self.quality.font_size = clamp_font_size(self.quality.font_size, 10.0);
        self.quality.radius = clamp_radius(self.quality.radius, 10.0);
    }
}

/// Built-in starting layouts. They set canvas, background and elements; users
/// can freely edit anything afterwards.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum IslandTemplate {
    #[default]
    Horizontal,
    Vertical,
    Square,
}

impl IslandTemplate {
    /// All built-in templates.
    pub const ALL: [IslandTemplate; 3] = [
        IslandTemplate::Horizontal,
        IslandTemplate::Vertical,
        IslandTemplate::Square,
    ];

    fn canvas(self) -> [f32; 2] {
        match self {
            IslandTemplate::Horizontal => ISLAND_DEFAULT_CANVAS,
            IslandTemplate::Vertical => [280.0, 400.0],
            IslandTemplate::Square => [320.0, 320.0],
        }
    }
}

/// A user-saved snapshot of the island layout (without runtime flags).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct IslandPreset {
    pub name: String,
    pub canvas: [f32; 2],
    pub background: IslandBackground,
    pub elements: IslandElements,
}

impl Default for IslandPreset {
    fn default() -> Self {
        Self {
            name: String::new(),
            canvas: IslandTemplate::Horizontal.canvas(),
            background: IslandBackground::default(),
            elements: IslandElements::default(),
        }
    }
}

/// Complete persisted preferences for the dynamic island overlay.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct IslandPrefs {
    /// Show the floating island viewport (default false).
    pub enabled: bool,
    /// Let clicks pass through to the app/game behind the island.
    pub click_through: bool,
    /// Top-left corner of the outer window in physical desktop pixels
    /// (Windows virtual desktop). `None` = default placement.
    pub position: Option<[i32; 2]>,
    /// Logical canvas size in points.
    pub canvas: [f32; 2],
    pub background: IslandBackground,
    pub elements: IslandElements,
    /// User-saved presets (max [`ISLAND_MAX_PRESETS`]).
    pub presets: Vec<IslandPreset>,
}

impl Default for IslandPrefs {
    fn default() -> Self {
        Self {
            enabled: false,
            click_through: false,
            position: None,
            canvas: ISLAND_DEFAULT_CANVAS,
            background: IslandBackground::default(),
            elements: IslandElements::default(),
            presets: Vec::new(),
        }
    }
}

impl IslandPrefs {
    /// Applies a built-in template, replacing canvas, background and elements
    /// while preserving `enabled`, `click_through`, `position` and `presets`.
    pub fn apply_template(&mut self, template: IslandTemplate) {
        self.canvas = template.canvas();
        self.background = IslandBackground::default();
        self.elements = IslandElements::template(template);
    }

    /// Clamps every value to the supported ranges and keeps element/preset
    /// rectangles inside the canvas. Idempotent; call on load and after edits.
    pub fn sanitize(&mut self) {
        sanitize_canvas(&mut self.canvas);
        self.background.sanitize();
        self.elements.sanitize(self.canvas);

        let mut presets = Vec::with_capacity(self.presets.len().min(ISLAND_MAX_PRESETS));
        for mut preset in std::mem::take(&mut self.presets) {
            let name = preset.name.trim().to_owned();
            if name.is_empty() {
                continue;
            }
            if presets.len() >= ISLAND_MAX_PRESETS {
                break;
            }
            preset.name = name;
            sanitize_canvas(&mut preset.canvas);
            preset.background.sanitize();
            preset.elements.sanitize(preset.canvas);
            presets.push(preset);
        }
        self.presets = presets;
    }
}

/// Returns `value` when finite, otherwise `fallback`.
fn finite_or(value: f32, fallback: f32) -> f32 {
    if value.is_finite() { value } else { fallback }
}

/// Clamps a finite-or-fallback float into `min..=max`.
fn clamp_finite(value: f32, min: f32, max: f32, fallback: f32) -> f32 {
    finite_or(value, fallback).clamp(min, max)
}

fn clamp_font_size(value: f32, fallback: f32) -> f32 {
    clamp_finite(value, MIN_FONT_SIZE, MAX_FONT_SIZE, fallback)
}

fn clamp_radius(value: f32, fallback: f32) -> f32 {
    clamp_finite(value, 0.0, MAX_RADIUS, fallback)
}

fn sanitize_canvas(canvas: &mut [f32; 2]) {
    for axis in 0..2 {
        canvas[axis] = clamp_finite(
            canvas[axis],
            ISLAND_MIN_CANVAS[axis],
            ISLAND_MAX_CANVAS[axis],
            ISLAND_DEFAULT_CANVAS[axis],
        );
    }
}

/// Clamps `rect` to the canvas: positive size within `min` and the canvas,
/// and top-left position relocated so the whole rectangle stays inside.
fn sanitize_rect(rect: &mut IslandRect, canvas: [f32; 2], min: [f32; 2]) {
    let min_w = min[0].min(canvas[0]);
    let min_h = min[1].min(canvas[1]);
    let w = finite_or(rect.w, min_w).clamp(min_w, canvas[0]);
    let h = finite_or(rect.h, min_h).clamp(min_h, canvas[1]);
    let max_x = (canvas[0] - w).max(0.0);
    let max_y = (canvas[1] - h).max(0.0);
    let x = finite_or(rect.x, 0.0).clamp(0.0, max_x);
    let y = finite_or(rect.y, 0.0).clamp(0.0, max_y);
    *rect = IslandRect::new(x, y, w, h);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_preset(name: &str) -> IslandPreset {
        IslandPreset {
            name: name.to_owned(),
            canvas: [320.0, 320.0],
            background: IslandBackground::default(),
            elements: IslandElements::template(IslandTemplate::Square),
        }
    }

    #[test]
    fn island_defaults_and_serde_roundtrip() {
        let prefs = IslandPrefs::default();
        assert!(!prefs.enabled);
        assert!(!prefs.click_through);
        assert_eq!(prefs.position, None);
        assert_eq!(prefs.canvas, [440.0, 88.0]);
        assert!(prefs.presets.is_empty());
        assert_eq!(IslandTemplate::default(), IslandTemplate::Horizontal);
        assert_eq!(
            prefs.elements,
            IslandElements::template(IslandTemplate::Horizontal)
        );

        let mut custom = prefs.clone();
        custom.enabled = true;
        custom.click_through = true;
        custom.position = Some([120, -40]);
        custom.canvas = [500.0, 120.0];
        custom.background.color = [1, 2, 3, 4];
        custom.background.corner_radius = 12.5;
        custom.background.border_color = [5, 6, 7, 8];
        custom.background.border_width = 2.0;
        custom.elements.title.font_size = 22.0;
        custom.elements.title.weight = TextWeight::Semibold;
        custom.elements.title.align = TextAlign::Center;
        custom.elements.title.wrap = true;
        custom.elements.title.color = [9, 10, 11, 12];
        custom.elements.album.visible = true;
        custom.elements.time.format = TimeFormat::Remaining;
        custom.elements.progress.seek_on_click = false;
        custom.elements.lyrics.max_lines = 3;
        custom.elements.lyrics.weight_active = TextWeight::Regular;
        custom.elements.controls.icon_size = 21.0;
        custom.elements.quality.visible = true;
        custom.elements.cover.corner_radius = 20.0;
        custom.presets.push(sample_preset("Noche"));

        let json = serde_json::to_string(&custom).unwrap();
        let decoded: IslandPrefs = serde_json::from_str(&json).unwrap();
        assert_eq!(decoded, custom);
    }

    #[test]
    fn templates_fit_canvas_and_sanitize_keeps_elements_inside() {
        for template in IslandTemplate::ALL {
            let mut prefs = IslandPrefs::default();
            prefs.apply_template(template);
            let canvas = prefs.canvas;
            for kind in IslandElementKind::ALL {
                let rect = prefs.elements.rect(kind);
                let visible = prefs.elements.visible(kind);
                assert!(visible || !visible);
                assert!(rect.x >= 0.0, "{template:?} {kind:?} x fuera: {rect:?}");
                assert!(rect.y >= 0.0, "{template:?} {kind:?} y fuera: {rect:?}");
                assert!(
                    rect.x + rect.w <= canvas[0] + f32::EPSILON,
                    "{template:?} {kind:?} se sale a la derecha: {rect:?} en {canvas:?}"
                );
                assert!(
                    rect.y + rect.h <= canvas[1] + f32::EPSILON,
                    "{template:?} {kind:?} se sale abajo: {rect:?} en {canvas:?}"
                );
            }
        }

        let mut prefs = IslandPrefs {
            enabled: true,
            click_through: true,
            position: Some([10, 20]),
            presets: vec![sample_preset("Mío")],
            ..IslandPrefs::default()
        };
        let saved_presets = prefs.presets.clone();
        prefs.background.color = [9, 9, 9, 9];
        prefs.elements.title.visible = false;

        prefs.apply_template(IslandTemplate::Vertical);

        assert_eq!(prefs.canvas, [280.0, 400.0]);
        assert_ne!(prefs.background.color, [9, 9, 9, 9]);
        assert_eq!(
            prefs.elements,
            IslandElements::template(IslandTemplate::Vertical)
        );
        assert!(prefs.enabled);
        assert!(prefs.click_through);
        assert_eq!(prefs.position, Some([10, 20]));
        assert_eq!(prefs.presets, saved_presets);
    }

    #[test]
    fn sanitize_clamps_extreme_values() {
        let mut prefs = IslandPrefs {
            canvas: [1.0, 99999.0],
            ..IslandPrefs::default()
        };
        prefs.elements.title.rect = IslandRect::new(500.0, 500.0, 100.0, 40.0);
        prefs.elements.cover.rect = IslandRect::new(-30.0, -10.0, 64.0, 64.0);
        prefs.elements.title.font_size = 0.0;
        prefs.elements.artist.font_size = 999.0;
        prefs.elements.time.font_size = 0.0;
        prefs.elements.lyrics.font_size = 999.0;
        prefs.elements.quality.font_size = 999.0;
        prefs.background.corner_radius = 999.0;
        prefs.background.border_width = 99.0;
        prefs.elements.cover.corner_radius = 250.0;
        prefs.elements.progress.radius = 999.0;
        prefs.elements.controls.button_radius = 999.0;
        prefs.elements.quality.radius = 300.0;
        prefs.elements.lyrics.max_lines = 0;
        for i in 0..25 {
            prefs.presets.push(sample_preset(&format!("Preset {i}")));
        }
        prefs.presets.push(sample_preset("   "));

        prefs.sanitize();

        assert_eq!(prefs.canvas, [ISLAND_MIN_CANVAS[0], ISLAND_MAX_CANVAS[1]]);
        for kind in IslandElementKind::ALL {
            let rect = prefs.elements.rect(kind);
            assert!(rect.w > 0.0 && rect.h > 0.0, "{kind:?}: {rect:?}");
            assert!(
                rect.x >= 0.0 && rect.x + rect.w <= prefs.canvas[0] + f32::EPSILON,
                "{kind:?} horizontal fuera: {rect:?} en {:?}",
                prefs.canvas
            );
            assert!(
                rect.y >= 0.0 && rect.y + rect.h <= prefs.canvas[1] + f32::EPSILON,
                "{kind:?} vertical fuera: {rect:?} en {:?}",
                prefs.canvas
            );
        }
        assert_eq!(prefs.elements.title.font_size, 8.0);
        assert_eq!(prefs.elements.artist.font_size, 72.0);
        assert_eq!(prefs.elements.time.font_size, 8.0);
        assert_eq!(prefs.elements.lyrics.font_size, 72.0);
        assert_eq!(prefs.elements.quality.font_size, 72.0);
        assert_eq!(prefs.background.corner_radius, 200.0);
        assert_eq!(prefs.background.border_width, 8.0);
        assert_eq!(prefs.elements.cover.corner_radius, 200.0);
        assert_eq!(prefs.elements.progress.radius, 200.0);
        assert_eq!(prefs.elements.controls.button_radius, 200.0);
        assert_eq!(prefs.elements.quality.radius, 200.0);
        assert_eq!(prefs.elements.lyrics.max_lines, 1);
        assert_eq!(prefs.presets.len(), ISLAND_MAX_PRESETS);
        assert!(
            prefs
                .presets
                .iter()
                .all(|preset| !preset.name.trim().is_empty())
        );

        let mut upper = IslandPrefs::default();
        upper.elements.lyrics.max_lines = 99;
        upper.elements.title.font_size = -5.0;
        upper.sanitize();
        assert_eq!(upper.elements.lyrics.max_lines, 3);
        assert_eq!(upper.elements.title.font_size, 8.0);

        let snapshot = prefs.clone();
        prefs.sanitize();
        assert_eq!(prefs, snapshot, "sanitize debe ser idempotente");
    }
}
