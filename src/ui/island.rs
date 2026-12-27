//! UI state for the floating dynamic island overlay.
//!
//! Holds only in-memory runtime state (never persisted in `Prefs`): edit mode,
//! current selection, viewport bookkeeping, and the debounce timer for island
//! preference writes. Viewport rendering is added on top of this state.

use std::time::Instant;

use crate::island::{IslandElementKind, PresetError};

/// Runtime UI state of the dynamic island (not serialized).
#[derive(Default)]
pub struct IslandUiState {
    pub editing: bool,
    pub selected: Option<IslandElementKind>,
    pub viewport_open: bool,
    pub last_inner_size: Option<[f32; 2]>,
    pub last_mouse_passthrough: Option<bool>,
    pub prefs_dirty_since: Option<Instant>,
    pub preset_name: String,
    pub preset_error: Option<PresetError>,
}
