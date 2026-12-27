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

/// Which corner of a rectangle is being dragged while resizing it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ResizeCorner {
    TopLeft,
    TopRight,
    BottomLeft,
    BottomRight,
}

impl IslandRect {
    pub const fn new(x: f32, y: f32, w: f32, h: f32) -> Self {
        Self { x, y, w, h }
    }

    /// Returns whether `point` lies inside the rectangle (edges inclusive).
    pub fn contains(&self, point: [f32; 2]) -> bool {
        point[0] >= self.x
            && point[0] <= self.x + self.w
            && point[1] >= self.y
            && point[1] <= self.y + self.h
    }

    /// Translates the rectangle by `delta`, clamping its size to `min` and the
    /// canvas and its position so the whole rectangle stays inside `canvas`.
    pub fn moved(self, delta: [f32; 2], canvas: [f32; 2], min: [f32; 2]) -> Self {
        let mut rect = Self::new(
            self.x + finite_or(delta[0], 0.0),
            self.y + finite_or(delta[1], 0.0),
            self.w,
            self.h,
        );
        sanitize_rect(&mut rect, canvas, min);
        rect
    }

    /// Resizes the rectangle by dragging `corner` by `delta`, keeping the
    /// opposite corner anchored when possible, never going below `min` or
    /// outside `canvas`.
    pub fn resized(
        self,
        corner: ResizeCorner,
        delta: [f32; 2],
        canvas: [f32; 2],
        min: [f32; 2],
    ) -> Self {
        let dx = finite_or(delta[0], 0.0);
        let dy = finite_or(delta[1], 0.0);
        let min_w = min[0].min(canvas[0]);
        let min_h = min[1].min(canvas[1]);
        let mut left = self.x;
        let mut right = self.x + self.w;
        let mut top = self.y;
        let mut bottom = self.y + self.h;

        match corner {
            ResizeCorner::TopLeft | ResizeCorner::BottomLeft => {
                let lower = (right - canvas[0]).max(0.0);
                let upper = (right - min_w).max(lower);
                left = (left + dx).clamp(lower, upper);
            }
            ResizeCorner::TopRight | ResizeCorner::BottomRight => {
                let lower = (left + min_w).min(canvas[0]);
                right = (right + dx).clamp(lower, canvas[0]);
            }
        }
        match corner {
            ResizeCorner::TopLeft | ResizeCorner::TopRight => {
                let lower = (bottom - canvas[1]).max(0.0);
                let upper = (bottom - min_h).max(lower);
                top = (top + dy).clamp(lower, upper);
            }
            ResizeCorner::BottomLeft | ResizeCorner::BottomRight => {
                let lower = (top + min_h).min(canvas[1]);
                bottom = (bottom + dy).clamp(lower, canvas[1]);
            }
        }

        let mut rect = Self::new(left, top, (right - left).max(0.0), (bottom - top).max(0.0));
        sanitize_rect(&mut rect, canvas, min);
        rect
    }
}

/// Returns the four square resize handles of `size` centered on the corners of
/// `rect`, in the order TopLeft, TopRight, BottomLeft, BottomRight.
pub fn corner_handles(rect: IslandRect, size: f32) -> [(ResizeCorner, IslandRect); 4] {
    let half = size / 2.0;
    let left = rect.x - half;
    let right = rect.x + rect.w - half;
    let top = rect.y - half;
    let bottom = rect.y + rect.h - half;
    [
        (
            ResizeCorner::TopLeft,
            IslandRect::new(left, top, size, size),
        ),
        (
            ResizeCorner::TopRight,
            IslandRect::new(right, top, size, size),
        ),
        (
            ResizeCorner::BottomLeft,
            IslandRect::new(left, bottom, size, size),
        ),
        (
            ResizeCorner::BottomRight,
            IslandRect::new(right, bottom, size, size),
        ),
    ]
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

    /// Minimum size per element kind, enforced by sanitization and editing.
    pub fn min_size(self) -> [f32; 2] {
        match self {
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

    /// Returns the topmost element under `point` using inverse paint order:
    /// Controls, Lyrics, Quality, Time, Album, Artist, Title, Progress, Cover.
    /// Visible elements take priority; hidden ones are only considered when
    /// `include_hidden` is true and no visible element contains `point`.
    pub fn hit_test(&self, point: [f32; 2], include_hidden: bool) -> Option<IslandElementKind> {
        const ORDER: [IslandElementKind; 9] = [
            IslandElementKind::Controls,
            IslandElementKind::Lyrics,
            IslandElementKind::Quality,
            IslandElementKind::Time,
            IslandElementKind::Album,
            IslandElementKind::Artist,
            IslandElementKind::Title,
            IslandElementKind::Progress,
            IslandElementKind::Cover,
        ];
        let visible_hit = ORDER
            .iter()
            .copied()
            .find(|&kind| self.visible(kind) && self.rect(kind).contains(point));
        if visible_hit.is_some() || !include_hidden {
            return visible_hit;
        }
        ORDER
            .iter()
            .copied()
            .find(|&kind| !self.visible(kind) && self.rect(kind).contains(point))
    }

    fn sanitize(&mut self, canvas: [f32; 2]) {
        for kind in IslandElementKind::ALL {
            sanitize_rect(self.rect_mut(kind), canvas, kind.min_size());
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

/// Error returned when saving a user preset fails.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PresetError {
    /// The trimmed preset name is empty.
    EmptyName,
    /// [`ISLAND_MAX_PRESETS`] presets are already stored.
    LimitReached,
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

    /// Saves the current canvas, background and elements as a preset named
    /// `name` (trimmed). An existing preset with the exact same trimmed name
    /// is replaced; otherwise a new preset is appended while fewer than
    /// [`ISLAND_MAX_PRESETS`] are stored.
    pub fn save_preset(&mut self, name: &str) -> Result<(), PresetError> {
        let name = name.trim();
        if name.is_empty() {
            return Err(PresetError::EmptyName);
        }
        let preset = IslandPreset {
            name: name.to_owned(),
            canvas: self.canvas,
            background: self.background.clone(),
            elements: self.elements.clone(),
        };
        if let Some(existing) = self.presets.iter_mut().find(|item| item.name == name) {
            *existing = preset;
            return Ok(());
        }
        if self.presets.len() >= ISLAND_MAX_PRESETS {
            return Err(PresetError::LimitReached);
        }
        self.presets.push(preset);
        Ok(())
    }

    /// Loads preset `index`, replacing canvas, background and elements while
    /// preserving `enabled`, `click_through`, `position` and `presets`.
    /// Returns `false` when `index` is out of range.
    pub fn load_preset(&mut self, index: usize) -> bool {
        let Some(preset) = self.presets.get(index).cloned() else {
            return false;
        };
        self.canvas = preset.canvas;
        self.background = preset.background;
        self.elements = preset.elements;
        true
    }

    /// Deletes preset `index`; returns `false` when `index` is out of range.
    pub fn delete_preset(&mut self, index: usize) -> bool {
        if index >= self.presets.len() {
            return false;
        }
        self.presets.remove(index);
        true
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
                let expected_visible = match kind {
                    IslandElementKind::Album | IslandElementKind::Quality => false,
                    IslandElementKind::Lyrics => template != IslandTemplate::Horizontal,
                    _ => true,
                };
                assert_eq!(
                    visible, expected_visible,
                    "{template:?} {kind:?} visibilidad inesperada"
                );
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

    #[test]
    fn presets_save_overwrite_load_delete_and_limit() {
        let mut prefs = IslandPrefs {
            enabled: true,
            click_through: true,
            position: Some([12, 34]),
            ..IslandPrefs::default()
        };

        assert_eq!(prefs.save_preset(""), Err(PresetError::EmptyName));
        assert_eq!(prefs.save_preset("   "), Err(PresetError::EmptyName));
        assert!(prefs.presets.is_empty());

        prefs.canvas = [500.0, 120.0];
        prefs.background.color = [1, 2, 3, 4];
        prefs.elements.title.font_size = 22.0;
        prefs.elements.title.rect = IslandRect::new(100.0, 12.0, 180.0, 26.0);

        assert_eq!(prefs.save_preset("  Noche  "), Ok(()));
        assert_eq!(prefs.presets.len(), 1);
        assert_eq!(prefs.presets[0].name, "Noche");
        assert_eq!(prefs.presets[0].canvas, [500.0, 120.0]);
        assert_eq!(prefs.presets[0].background.color, [1, 2, 3, 4]);
        assert_eq!(
            prefs.presets[0].elements.title.rect,
            IslandRect::new(100.0, 12.0, 180.0, 26.0)
        );
        assert_eq!(prefs.presets[0].elements.title.font_size, 22.0);

        // Modificar las prefs y recargar el preset restaura sólo el snapshot.
        let saved_presets = prefs.presets.clone();
        prefs.canvas = [300.0, 300.0];
        prefs.background = IslandBackground::default();
        prefs.background.color = [9, 9, 9, 9];
        prefs.elements = IslandElements::template(IslandTemplate::Vertical);
        prefs.enabled = false;
        prefs.click_through = false;
        prefs.position = Some([99, 100]);

        assert!(prefs.load_preset(0));
        assert_eq!(prefs.canvas, [500.0, 120.0]);
        assert_eq!(prefs.background.color, [1, 2, 3, 4]);
        assert_eq!(prefs.elements.title.font_size, 22.0);
        assert_eq!(
            prefs.elements.title.rect,
            IslandRect::new(100.0, 12.0, 180.0, 26.0)
        );
        // Flags de runtime y lista de presets no se tocan al cargar.
        assert!(!prefs.enabled);
        assert!(!prefs.click_through);
        assert_eq!(prefs.position, Some([99, 100]));
        assert_eq!(prefs.presets, saved_presets);
        assert!(!prefs.load_preset(1));

        // Guardar el mismo nombre (aun con espacios) reemplaza sin duplicar.
        prefs.canvas = [280.0, 400.0];
        prefs.background.color = [5, 6, 7, 8];
        prefs.elements.title.font_size = 30.0;
        assert_eq!(prefs.save_preset("Noche"), Ok(()));
        assert_eq!(prefs.presets.len(), 1);
        assert_eq!(prefs.presets[0].name, "Noche");
        assert_eq!(prefs.presets[0].canvas, [280.0, 400.0]);
        assert_eq!(prefs.presets[0].background.color, [5, 6, 7, 8]);
        assert_eq!(prefs.presets[0].elements.title.font_size, 30.0);

        // Hasta ISLAND_MAX_PRESETS; el siguiente nombre distinto falla.
        for i in 1..ISLAND_MAX_PRESETS {
            assert_eq!(prefs.save_preset(&format!("Preset {i}")), Ok(()));
        }
        assert_eq!(prefs.presets.len(), ISLAND_MAX_PRESETS);
        assert_eq!(prefs.save_preset("Extra"), Err(PresetError::LimitReached));
        assert_eq!(prefs.presets.len(), ISLAND_MAX_PRESETS);
        // Reemplazar un nombre existente sigue permitido con el límite lleno.
        assert_eq!(prefs.save_preset("Noche"), Ok(()));
        assert_eq!(prefs.presets.len(), ISLAND_MAX_PRESETS);

        // Borrar fuera de rango devuelve false y no modifica la lista.
        assert!(!prefs.delete_preset(ISLAND_MAX_PRESETS));
        assert!(!prefs.delete_preset(usize::MAX));
        assert_eq!(prefs.presets.len(), ISLAND_MAX_PRESETS);
        // Borrar en rango devuelve true y libera un lugar.
        assert!(prefs.delete_preset(1));
        assert_eq!(prefs.presets.len(), ISLAND_MAX_PRESETS - 1);
        assert_eq!(prefs.save_preset("Extra"), Ok(()));
        assert_eq!(prefs.presets.len(), ISLAND_MAX_PRESETS);
    }

    #[test]
    fn moving_rect_clamps_inside_canvas() {
        let rect = IslandRect::new(10.0, 10.0, 100.0, 40.0);
        let canvas = [300.0, 200.0];
        let min = [40.0, 20.0];

        assert_eq!(
            rect.moved([-50.0, -50.0], canvas, min),
            IslandRect::new(0.0, 0.0, 100.0, 40.0)
        );
        assert_eq!(
            rect.moved([20.0, 15.0], canvas, min),
            IslandRect::new(30.0, 25.0, 100.0, 40.0)
        );

        let far = rect.moved([500.0, 500.0], canvas, min);
        assert_eq!(far, IslandRect::new(200.0, 160.0, 100.0, 40.0));
        assert_eq!(far.x + far.w, 300.0);
        assert_eq!(far.y + far.h, 200.0);
    }

    #[test]
    fn resizing_each_corner_respects_min_and_canvas() {
        assert_eq!(IslandElementKind::Cover.min_size(), [24.0, 24.0]);
        assert_eq!(IslandElementKind::Title.min_size(), [40.0, 14.0]);
        assert_eq!(IslandElementKind::Artist.min_size(), [40.0, 14.0]);
        assert_eq!(IslandElementKind::Album.min_size(), [40.0, 14.0]);
        assert_eq!(IslandElementKind::Time.min_size(), [40.0, 14.0]);
        assert_eq!(IslandElementKind::Progress.min_size(), [40.0, 4.0]);
        assert_eq!(IslandElementKind::Lyrics.min_size(), [60.0, 16.0]);
        assert_eq!(IslandElementKind::Controls.min_size(), [72.0, 20.0]);
        assert_eq!(IslandElementKind::Quality.min_size(), [28.0, 14.0]);

        let canvas = [300.0, 200.0];
        let min = [40.0, 20.0];
        let start = IslandRect::new(40.0, 30.0, 100.0, 60.0);

        // Agrandar dentro del canvas conservando el ancla opuesta.
        assert_eq!(
            start.resized(ResizeCorner::BottomRight, [50.0, 30.0], canvas, min),
            IslandRect::new(40.0, 30.0, 150.0, 90.0)
        );
        assert_eq!(
            start.resized(ResizeCorner::TopLeft, [-30.0, -20.0], canvas, min),
            IslandRect::new(10.0, 10.0, 130.0, 80.0)
        );
        assert_eq!(
            start.resized(ResizeCorner::TopRight, [50.0, -20.0], canvas, min),
            IslandRect::new(40.0, 10.0, 150.0, 80.0)
        );
        assert_eq!(
            start.resized(ResizeCorner::BottomLeft, [-30.0, 30.0], canvas, min),
            IslandRect::new(10.0, 30.0, 130.0, 90.0)
        );

        // Achicar más allá del mínimo por cada esquina.
        assert_eq!(
            start.resized(ResizeCorner::BottomRight, [-1000.0, -1000.0], canvas, min),
            IslandRect::new(40.0, 30.0, 40.0, 20.0)
        );
        assert_eq!(
            start.resized(ResizeCorner::TopLeft, [1000.0, 1000.0], canvas, min),
            IslandRect::new(100.0, 70.0, 40.0, 20.0)
        );
        assert_eq!(
            start.resized(ResizeCorner::TopRight, [-1000.0, 1000.0], canvas, min),
            IslandRect::new(40.0, 70.0, 40.0, 20.0)
        );
        assert_eq!(
            start.resized(ResizeCorner::BottomLeft, [1000.0, -1000.0], canvas, min),
            IslandRect::new(100.0, 30.0, 40.0, 20.0)
        );

        // Agrandar más allá del canvas por cada esquina.
        assert_eq!(
            start.resized(ResizeCorner::BottomRight, [1000.0, 1000.0], canvas, min),
            IslandRect::new(40.0, 30.0, 260.0, 170.0)
        );
        assert_eq!(
            start.resized(ResizeCorner::TopLeft, [-1000.0, -1000.0], canvas, min),
            IslandRect::new(0.0, 0.0, 140.0, 90.0)
        );
        assert_eq!(
            start.resized(ResizeCorner::TopRight, [1000.0, -1000.0], canvas, min),
            IslandRect::new(40.0, 0.0, 260.0, 90.0)
        );
        assert_eq!(
            start.resized(ResizeCorner::BottomLeft, [-1000.0, 1000.0], canvas, min),
            IslandRect::new(0.0, 30.0, 140.0, 170.0)
        );

        // Invariantes para cualquier combinación de esquina y delta.
        let corners = [
            ResizeCorner::TopLeft,
            ResizeCorner::TopRight,
            ResizeCorner::BottomLeft,
            ResizeCorner::BottomRight,
        ];
        let deltas = [
            [0.0, 0.0],
            [15.0, -10.0],
            [-15.0, 10.0],
            [1000.0, 1000.0],
            [-1000.0, -1000.0],
            [1000.0, -1000.0],
            [-1000.0, 1000.0],
            [37.5, 22.25],
        ];
        for corner in corners {
            for delta in deltas {
                let resized = start.resized(corner, delta, canvas, min);
                assert!(
                    resized.x >= 0.0 && resized.y >= 0.0,
                    "{corner:?} {delta:?} fuera: {resized:?}"
                );
                assert!(
                    resized.x + resized.w <= canvas[0] + f32::EPSILON
                        && resized.y + resized.h <= canvas[1] + f32::EPSILON,
                    "{corner:?} {delta:?} se sale: {resized:?}"
                );
                assert!(
                    resized.w >= min[0] - f32::EPSILON && resized.h >= min[1] - f32::EPSILON,
                    "{corner:?} {delta:?} debajo del mínimo: {resized:?}"
                );
            }
        }
    }

    #[test]
    fn hit_test_prefers_topmost_visible_and_falls_back_to_hidden() {
        let mut elements = IslandElements::default();
        for kind in IslandElementKind::ALL {
            *elements.visible_mut(kind) = false;
        }
        elements.title.visible = true;
        elements.title.rect = IslandRect::new(100.0, 20.0, 120.0, 20.0);
        elements.controls.visible = true;
        elements.controls.rect = IslandRect::new(110.0, 30.0, 80.0, 30.0);
        elements.album.visible = false;
        elements.album.rect = IslandRect::new(10.0, 80.0, 60.0, 20.0);

        // Solapados: gana Controls (más arriba en el orden de pintado).
        assert_eq!(
            elements.hit_test([130.0, 35.0], false),
            Some(IslandElementKind::Controls)
        );
        // Ocultar Controls deja ver Title debajo.
        elements.controls.visible = false;
        assert_eq!(
            elements.hit_test([130.0, 35.0], false),
            Some(IslandElementKind::Title)
        );
        // Punto sólo dentro de Controls oculto: no se devuelve con include_hidden=false.
        assert_eq!(elements.hit_test([130.0, 50.0], false), None);
        assert_eq!(
            elements.hit_test([130.0, 50.0], true),
            Some(IslandElementKind::Controls)
        );
        // Elemento oculto libre: sólo aparece con include_hidden=true.
        assert_eq!(elements.hit_test([20.0, 90.0], false), None);
        assert_eq!(
            elements.hit_test([20.0, 90.0], true),
            Some(IslandElementKind::Album)
        );
        // Fuera de todo.
        assert_eq!(elements.hit_test([299.0, 199.0], true), None);

        // Orden completo de prioridad, de arriba hacia abajo.
        let order = [
            IslandElementKind::Controls,
            IslandElementKind::Lyrics,
            IslandElementKind::Quality,
            IslandElementKind::Time,
            IslandElementKind::Album,
            IslandElementKind::Artist,
            IslandElementKind::Title,
            IslandElementKind::Progress,
            IslandElementKind::Cover,
        ];
        let shared = IslandRect::new(50.0, 50.0, 100.0, 40.0);
        let point = [80.0, 70.0];
        for i in 0..order.len() {
            let mut elements = IslandElements::default();
            for kind in IslandElementKind::ALL {
                *elements.rect_mut(kind) = shared;
                *elements.visible_mut(kind) = true;
            }
            for &kind in &order[..i] {
                *elements.visible_mut(kind) = false;
            }
            assert_eq!(
                elements.hit_test(point, false),
                Some(order[i]),
                "orden visible en posición {i}"
            );
        }
        // Mismo orden para ocultos cuando no hay coincidencias visibles.
        for i in 0..order.len() {
            let mut elements = IslandElements::default();
            for kind in IslandElementKind::ALL {
                *elements.rect_mut(kind) = shared;
                *elements.visible_mut(kind) = false;
            }
            for &kind in &order[..i] {
                *elements.rect_mut(kind) = IslandRect::new(500.0, 500.0, 10.0, 10.0);
            }
            assert_eq!(elements.hit_test(point, false), None);
            assert_eq!(
                elements.hit_test(point, true),
                Some(order[i]),
                "orden oculto en posición {i}"
            );
        }
    }

    #[test]
    fn corner_handles_are_centered_on_four_corners() {
        let rect = IslandRect::new(40.0, 30.0, 100.0, 60.0);
        let size = 8.0;
        let handles = corner_handles(rect, size);
        assert_eq!(
            handles,
            [
                (ResizeCorner::TopLeft, IslandRect::new(36.0, 26.0, 8.0, 8.0)),
                (
                    ResizeCorner::TopRight,
                    IslandRect::new(136.0, 26.0, 8.0, 8.0)
                ),
                (
                    ResizeCorner::BottomLeft,
                    IslandRect::new(36.0, 86.0, 8.0, 8.0)
                ),
                (
                    ResizeCorner::BottomRight,
                    IslandRect::new(136.0, 86.0, 8.0, 8.0)
                ),
            ]
        );

        let expected_corners = [
            (ResizeCorner::TopLeft, [40.0, 30.0]),
            (ResizeCorner::TopRight, [140.0, 30.0]),
            (ResizeCorner::BottomLeft, [40.0, 90.0]),
            (ResizeCorner::BottomRight, [140.0, 90.0]),
        ];
        for ((corner, handle), (expected_corner, expected_center)) in
            handles.into_iter().zip(expected_corners)
        {
            assert_eq!(corner, expected_corner);
            assert_eq!(handle.w, size);
            assert_eq!(handle.h, size);
            assert_eq!(handle.x + handle.w / 2.0, expected_center[0]);
            assert_eq!(handle.y + handle.h / 2.0, expected_center[1]);
            assert!(handle.contains(expected_center));
        }
    }
}
