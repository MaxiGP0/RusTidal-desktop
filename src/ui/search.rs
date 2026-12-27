//! Search view: debounced query field, result tabs with counts, paginated
//! rows and lazy loading of the non-active tabs.
//!
//! Every visible label comes from [`crate::i18n::strings`]; this module never
//! hardcodes user-facing copy.

use std::time::{Duration, Instant};

use eframe::egui::{self, Margin, RichText, Sense, Stroke, Vec2};

use crate::api::SearchKind;
use crate::app::{App, LibraryTab};
use crate::i18n::{self, Strings};
use crate::search::{SEARCH_MIN_CHARS, SEARCH_TABS, TabState};
use crate::ui::theme;
use crate::ui::widgets::{self, TrackRowActions};

/// Stable egui id of the search text field (used for focus requests/consume).
pub(crate) fn search_input_id() -> egui::Id {
    egui::Id::unique("search_input")
}

/// Maximum width available to the search field plus its clear button. The bar
/// stays compact on wide windows and shrinks with the content area when a side
/// panel is open or the window is narrow.
const SEARCH_FIELD_MAX_WIDTH: f32 = 520.0;
const SEARCH_FIELD_MIN_WIDTH: f32 = 120.0;
const SEARCH_CLEAR_WIDTH: f32 = 30.0; // 8 px item gap + 22 px clear button
/// Slim row height: the bar ends up only slightly taller than the 18 px search
/// icon instead of inheriting the theme's 34 px interactive control floor.
const SEARCH_ROW_HEIGHT: f32 = 22.0;
const SEARCH_ICON_PX: f32 = 18.0;
const SEARCH_FRAME_PADDING_Y: i8 = 2;

fn search_field_width(available_width: f32, clear_w: f32) -> f32 {
    (available_width.min(SEARCH_FIELD_MAX_WIDTH) - clear_w).max(SEARCH_FIELD_MIN_WIDTH)
}

/// Paints the Search view and drives debounce timing, lazy tab loads and
/// focus consumption for the current frame.
pub fn show(ui: &mut egui::Ui, app: &mut App) {
    let s = i18n::strings(app.lang);
    // Membership sets (favorite/follow) and playlist ownership are required
    // for accurate toggles and playlist classification even when Library was
    // never opened. Guards prevent duplicate requests and failure loops.
    match app.search.tab {
        SearchKind::Tracks => ensure_membership(app, LibraryTab::Tracks),
        SearchKind::Albums => ensure_membership(app, LibraryTab::Albums),
        SearchKind::Artists => ensure_membership(app, LibraryTab::Artists),
        SearchKind::Playlists => {}
    }
    app.ensure_search_ownership();
    let now = Instant::now();
    if let Some(query) = app.search.pending_debounce(now) {
        app.start_search(query);
    } else if let Some(remaining) = app.search.debounce_remaining(now) {
        // Wake the UI at the debounce deadline so an idle window still fires
        // the pending search without further input.
        ui.ctx()
            .request_repaint_after(remaining.max(Duration::from_millis(1)));
    }

    widgets::page_title(ui, s.nav_search);
    ui.add_space(14.0);

    let input_id = search_input_id();
    // Consume the focus request exactly once so the field is focused on entry
    // (nav click, Ctrl+F, Back) without stealing focus on later frames.
    if app.search.focused {
        ui.memory_mut(|memory| memory.request_focus(input_id));
        app.search.focused = false;
    }

    let mut submit = false;
    let mut clear_and_focus = false;
    let mut clear_and_unfocus = false;
    let focused_last_frame = ui.memory(|memory| memory.has_focus(input_id));
    widgets::input_frame(focused_last_frame)
        .inner_margin(Margin::symmetric(12, SEARCH_FRAME_PADDING_Y))
        .show(ui, |ui| {
            // TextEdit's min height follows spacing.interact_size.y (34 px in
            // the app theme); lower it only inside the search bar so the field
            // is as slim as its content.
            ui.spacing_mut().interact_size.y = SEARCH_ROW_HEIGHT;
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 8.0;
                let (icon_rect, _) =
                    ui.allocate_exact_size(Vec2::splat(SEARCH_ICON_PX), Sense::hover());
                paint_search_icon(ui.painter(), icon_rect, theme::TEXT_MUTED);
                let has_query = !app.search.query.is_empty();
                let clear_w = if has_query { SEARCH_CLEAR_WIDTH } else { 0.0 };
                let field_width = search_field_width(ui.available_width(), clear_w);
                let field = egui::TextEdit::singleline(&mut app.search.query)
                    .id(input_id)
                    .hint_text(s.search_placeholder)
                    .desired_width(field_width)
                    .font(theme::regular(14.5))
                    .frame(egui::Frame::NONE)
                    .margin(Margin::ZERO);
                let response = ui.add(field);
                if response.changed() {
                    let now = Instant::now();
                    let query = app.search.query.clone();
                    app.search.on_text_changed(query, now);
                    if app.search.query.trim().chars().count() < SEARCH_MIN_CHARS {
                        app.clear_search_results();
                    }
                }
                let enter = ui.input(|input| input.key_pressed(egui::Key::Enter));
                if enter && (response.has_focus() || response.lost_focus()) {
                    submit = true;
                }
                if response.has_focus() && ui.input(|input| input.key_pressed(egui::Key::Escape)) {
                    clear_and_unfocus = true;
                }
                if has_query
                    && crate::ui::controls::icon_glyph_button(ui, "✕", SEARCH_ROW_HEIGHT, true)
                        .on_hover_text(s.search_clear)
                        .clicked()
                {
                    clear_and_focus = true;
                }
            });
        });

    if clear_and_focus || clear_and_unfocus {
        app.search.query.clear();
        app.search.on_text_changed(String::new(), Instant::now());
        app.clear_search_results();
        if clear_and_focus {
            app.search.focused = true;
        } else {
            app.search.focused = false;
            ui.memory_mut(|memory| memory.surrender_focus(input_id));
        }
    } else if submit {
        if let Some(query) = app.search.submit_now() {
            app.start_search(query);
        }
    }

    ui.add_space(14.0);
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 8.0;
        for kind in SEARCH_TABS {
            let selected = app.search.tab == kind;
            let label = tab_label(app, kind, s);
            if crate::ui::controls::tab_button(ui, &label, selected).clicked() {
                app.select_search_tab(kind);
            }
        }
    });
    ui.add_space(14.0);

    // Membership failures for the active tab's hearts stay visible (and
    // retryable) even when search results themselves loaded or are absent.
    if let Some(tab) = membership_tab(app.search.tab) {
        membership_error(ui, app, tab, s);
    }

    if app.search.last_searched.is_none() {
        widgets::empty_state(ui, widgets::EmptyIcon::Search, s.search_hint);
        return;
    }

    // Keep rendering in sync with a tab switch triggered above.
    match app.search.tab {
        SearchKind::Tracks => tracks_tab(ui, app, s),
        SearchKind::Albums => albums_tab(ui, app, s),
        SearchKind::Artists => artists_tab(ui, app, s),
        SearchKind::Playlists => playlists_tab(ui, app, s),
    }
}

/// Loads the membership set backing the active results tab when it is neither
/// loaded, in flight, nor failed (failures wait for an explicit library retry,
/// so rendering never re-requests every frame).
fn ensure_membership(app: &mut App, tab: LibraryTab) {
    let index = tab.index();
    if !app.library.loaded[index]
        && !app.library.loading[index]
        && app.library.errors[index].is_none()
    {
        app.load_library_tab(tab);
    }
}

/// Library membership tab backing the row toggles of a results tab.
fn membership_tab(kind: SearchKind) -> Option<LibraryTab> {
    match kind {
        SearchKind::Tracks => Some(LibraryTab::Tracks),
        SearchKind::Albums => Some(LibraryTab::Albums),
        SearchKind::Artists => Some(LibraryTab::Artists),
        SearchKind::Playlists => None,
    }
}

/// Inline banner shown when the active results tab's favorite/follow
/// membership lookup failed: hearts stay disabled until Retry (or a Library
/// reload) succeeds, so toggles never mutate from an unknown baseline.
fn membership_error(ui: &mut egui::Ui, app: &mut App, tab: LibraryTab, s: &'static Strings) {
    let index = tab.index();
    if app.library.loaded[index] || app.library.loading[index] {
        return;
    }
    let Some(message) = app.library.errors[index].clone() else {
        return;
    };
    widgets::error_banner(ui, &message, s.common_retry, || {
        app.retry_library_tab(tab);
    });
    ui.add_space(10.0);
}

fn paint_search_icon(painter: &egui::Painter, rect: egui::Rect, color: eframe::egui::Color32) {
    let c = rect.center();
    let stroke = Stroke::new(1.6, color);
    painter.circle_stroke(c + Vec2::new(-2.0, -2.0), 5.2, stroke);
    painter.line_segment(
        [c + Vec2::new(1.8, 1.8), c + Vec2::new(6.0, 6.0)],
        Stroke::new(1.8, color),
    );
}

fn centered_message(ui: &mut egui::Ui, message: &str, _color: eframe::egui::Color32) {
    widgets::empty_state(ui, widgets::EmptyIcon::Music, message);
}

fn loading_state(ui: &mut egui::Ui, s: &'static Strings) {
    widgets::loading_state(ui, s.common_loading);
}

fn error_state(
    ui: &mut egui::Ui,
    app: &mut App,
    message: &str,
    tab: SearchKind,
    s: &'static Strings,
) {
    widgets::error_state(ui, message, s.common_retry, || {
        app.retry_search_tab(tab);
    });
}

fn inline_error(
    ui: &mut egui::Ui,
    app: &mut App,
    message: &str,
    tab: SearchKind,
    s: &'static Strings,
) {
    widgets::error_banner(ui, message, s.common_retry, || {
        app.retry_search_tab(tab);
    });
    ui.add_space(10.0);
}
fn tab_base_label(kind: SearchKind, s: &'static Strings) -> &'static str {
    match kind {
        SearchKind::Tracks => s.library_tracks,
        SearchKind::Albums => s.library_albums,
        SearchKind::Artists => s.library_artists,
        SearchKind::Playlists => s.library_playlists,
    }
}

/// Known result count for a tab: the server total when present, otherwise the
/// number of loaded rows once the tab has loaded.
fn known_count<T>(tab: &TabState<T>) -> Option<u32> {
    tab.total
        .or_else(|| tab.loaded.then_some(tab.items.len() as u32))
}

fn tab_count(app: &App, kind: SearchKind) -> Option<u32> {
    match kind {
        SearchKind::Tracks => known_count(&app.search.tracks),
        SearchKind::Albums => known_count(&app.search.albums),
        SearchKind::Artists => known_count(&app.search.artists),
        SearchKind::Playlists => known_count(&app.search.playlists),
    }
}

fn tab_label(app: &App, kind: SearchKind, s: &'static Strings) -> String {
    let base = tab_base_label(kind, s);
    match tab_count(app, kind) {
        Some(count) => s
            .search_tab_with_count
            .replace("{tab}", base)
            .replace("{count}", &count.to_string()),
        None => base.to_owned(),
    }
}

fn load_more_footer(
    ui: &mut egui::Ui,
    app: &mut App,
    kind: SearchKind,
    next: Option<&str>,
    loading: bool,
    s: &'static Strings,
) {
    if next.is_none() {
        return;
    }
    ui.add_space(10.0);
    ui.vertical_centered(|ui| {
        if crate::ui::controls::button(
            ui,
            s.load_more,
            crate::ui::controls::ButtonVariant::Secondary,
            !loading,
        )
        .clicked()
        {
            app.load_more_search(kind);
        }
        if loading {
            ui.add_space(6.0);
            ui.add(egui::Spinner::new().size(16.0).color(theme::ACCENT));
        }
    });
    ui.add_space(8.0);
}

fn tracks_tab(ui: &mut egui::Ui, app: &mut App, s: &'static Strings) {
    let TabState {
        items,
        next,
        loading,
        error,
        loaded,
        ..
    } = app.search.tracks.clone();
    if loading && !loaded {
        loading_state(ui, s);
        return;
    }
    if !loaded {
        match error {
            Some(message) => error_state(ui, app, &message, SearchKind::Tracks, s),
            None => loading_state(ui, s),
        }
        return;
    }
    if let Some(message) = error.as_deref() {
        inline_error(ui, app, message, SearchKind::Tracks, s);
    }
    let next_ref = next.as_deref();
    egui::ScrollArea::vertical()
        .auto_shrink([false, false])
        .show(ui, |ui| {
            if items.is_empty() {
                centered_message(ui, s.search_no_results, theme::TEXT_SECONDARY);
            } else {
                for (index, track) in items.iter().enumerate() {
                    let activated = widgets::show_track_row(
                        ui,
                        app,
                        track,
                        Some(index as u32 + 1),
                        TrackRowActions {
                            play_on_double_click: false,
                            duplicate_ordinal: widgets::track_duplicate_ordinal(&items, index),
                        },
                    );
                    if activated {
                        app.play_now(&items, index, false);
                    }
                }
            }
            load_more_footer(ui, app, SearchKind::Tracks, next_ref, loading, s);
        });
}

fn albums_tab(ui: &mut egui::Ui, app: &mut App, s: &'static Strings) {
    let TabState {
        items,
        next,
        loading,
        error,
        loaded,
        ..
    } = app.search.albums.clone();
    if loading && !loaded {
        loading_state(ui, s);
        return;
    }
    if !loaded {
        match error {
            Some(message) => error_state(ui, app, &message, SearchKind::Albums, s),
            None => loading_state(ui, s),
        }
        return;
    }
    if let Some(message) = error.as_deref() {
        inline_error(ui, app, message, SearchKind::Albums, s);
    }
    let next_ref = next.as_deref();
    egui::ScrollArea::vertical()
        .auto_shrink([false, false])
        .show(ui, |ui| {
            if items.is_empty() {
                centered_message(ui, s.search_no_results, theme::TEXT_SECONDARY);
            } else {
                for album in &items {
                    if widgets::show_album_row(ui, app, album) {
                        app.open_album(album.id);
                    }
                }
            }
            load_more_footer(ui, app, SearchKind::Albums, next_ref, loading, s);
        });
}

fn artists_tab(ui: &mut egui::Ui, app: &mut App, s: &'static Strings) {
    let TabState {
        items,
        next,
        loading,
        error,
        loaded,
        ..
    } = app.search.artists.clone();
    if loading && !loaded {
        loading_state(ui, s);
        return;
    }
    if !loaded {
        match error {
            Some(message) => error_state(ui, app, &message, SearchKind::Artists, s),
            None => loading_state(ui, s),
        }
        return;
    }
    if let Some(message) = error.as_deref() {
        inline_error(ui, app, message, SearchKind::Artists, s);
    }
    let next_ref = next.as_deref();
    egui::ScrollArea::vertical()
        .auto_shrink([false, false])
        .show(ui, |ui| {
            if items.is_empty() {
                centered_message(ui, s.search_no_results, theme::TEXT_SECONDARY);
            } else {
                for artist in &items {
                    if widgets::show_artist_row(ui, app, artist) {
                        app.open_artist(artist.id, artist.name.clone());
                    }
                }
            }
            load_more_footer(ui, app, SearchKind::Artists, next_ref, loading, s);
        });
}

fn playlists_tab(ui: &mut egui::Ui, app: &mut App, s: &'static Strings) {
    let TabState {
        items,
        next,
        loading,
        error,
        loaded,
        ..
    } = app.search.playlists.clone();
    if loading && !loaded {
        loading_state(ui, s);
        return;
    }
    if !loaded {
        match error {
            Some(message) => error_state(ui, app, &message, SearchKind::Playlists, s),
            None => loading_state(ui, s),
        }
        return;
    }
    if let Some(message) = error.as_deref() {
        inline_error(ui, app, message, SearchKind::Playlists, s);
    }
    if !app.library.owned_ids_loaded {
        if app.search_ownership_failed() {
            ownership_error(ui, app, s);
        } else if app.search_ownership_loading() {
            ui.horizontal(|ui| {
                ui.spinner();
                ui.label(
                    RichText::new(s.common_loading)
                        .font(theme::regular(12.5))
                        .color(theme::TEXT_SECONDARY),
                );
            });
            ui.add_space(8.0);
        }
    }
    let next_ref = next.as_deref();
    egui::ScrollArea::vertical()
        .auto_shrink([false, false])
        .show(ui, |ui| {
            if items.is_empty() {
                centered_message(ui, s.search_no_results, theme::TEXT_SECONDARY);
            } else {
                for playlist in &items {
                    // `open_search_playlist` refuses to navigate until playlist
                    // ownership is known, so a wrong kind can never be stored.
                    if widgets::show_playlist_row(ui, app, playlist) {
                        let _ = app.open_search_playlist(playlist);
                    }
                }
            }
            load_more_footer(ui, app, SearchKind::Playlists, next_ref, loading, s);
        });
}

/// Inline Retry banner shown when Search's playlist ownership lookup failed;
/// until it succeeds playlist rows cannot be opened (no wrong `kind`).
fn ownership_error(ui: &mut egui::Ui, app: &mut App, s: &'static Strings) {
    widgets::error_banner(
        ui,
        s.search_playlist_ownership_failed,
        s.common_retry,
        || {
            app.retry_search_ownership();
        },
    );
    ui.add_space(10.0);
}

#[cfg(test)]
mod tests {
    use super::*;
    use eframe::egui::{Pos2, Rect, Shape};

    use crate::api::{Album, Artist, ArtistRef, Playlist, Track};
    use crate::app::{LoginUiState, View};
    use crate::config::{APP_DIR, Config, ConfigWriter, Paths};
    use crate::i18n::Language;

    fn test_app(
        dir: &tempfile::TempDir,
    ) -> (
        App,
        tokio::sync::mpsc::UnboundedReceiver<crate::api::worker::WorkerCmd>,
    ) {
        let paths = Paths::at(
            dir.path().join("roaming").join(APP_DIR),
            dir.path().join("local").join(APP_DIR),
        );
        let (cmds, cmd_rx) = tokio::sync::mpsc::unbounded_channel();
        let (_event_tx, api_rx) = tokio::sync::mpsc::unbounded_channel();
        let writer = ConfigWriter::spawn(paths.clone());
        let config = Config {
            access_token: Some("access".to_owned()),
            refresh_token: Some("refresh".to_owned()),
            expires_at: Some("2030-01-01T00:00:00Z".to_owned()),
            ..Config::default()
        };
        let app = App::new_for_tests(
            paths,
            config,
            Language::En,
            crate::api::ApiHandle { cmds },
            api_rx,
            writer,
            LoginUiState::Idle,
        );
        (app, cmd_rx)
    }

    fn rendered_texts(output: &egui::FullOutput) -> Vec<String> {
        fn walk(shape: &Shape, out: &mut Vec<String>) {
            match shape {
                Shape::Text(text) => out.push(text.galley.text().to_owned()),
                Shape::Vec(shapes) => {
                    for shape in shapes {
                        walk(shape, out);
                    }
                }
                _ => {}
            }
        }
        let mut out = Vec::new();
        for clipped in &output.shapes {
            walk(&clipped.shape, &mut out);
        }
        out
    }

    fn run_frame(app: &mut App) -> (Vec<String>, egui::Context) {
        let ctx = egui::Context::default();
        let input = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, egui::vec2(1100.0, 800.0))),
            ..Default::default()
        };
        let output = ctx.run_ui(input, |ui| {
            egui::CentralPanel::default().show(ui, |ui| show(ui, app));
        });
        let texts = rendered_texts(&output);
        output.drop_without_applying_deltas();
        (texts, ctx)
    }

    fn has(texts: &[String], needle: &str) -> bool {
        texts.iter().any(|text| text == needle)
    }

    /// Widest framed input surface (`theme::SURFACE` rounded rect of search-bar
    /// height) painted in the frame: `(width, height)`.
    fn search_frame_size(output: &egui::FullOutput) -> (f32, f32) {
        fn walk(shape: &Shape, best: &mut Option<Rect>) {
            match shape {
                Shape::Rect(rect)
                    if rect.fill == theme::SURFACE
                        && rect.rect.width() > 100.0
                        && (20.0..=70.0).contains(&rect.rect.height()) =>
                {
                    if best.is_none_or(|current| rect.rect.width() > current.width()) {
                        *best = Some(rect.rect);
                    }
                }
                Shape::Vec(shapes) => {
                    for shape in shapes {
                        walk(shape, best);
                    }
                }
                _ => {}
            }
        }
        let mut best = None;
        for clipped in &output.shapes {
            walk(&clipped.shape, &mut best);
        }
        best.map_or((0.0, 0.0), |rect| (rect.width(), rect.height()))
    }

    fn run_frame_in(app: &mut App, width: f32) -> egui::FullOutput {
        let ctx = egui::Context::default();
        ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, egui::vec2(width, 800.0))),
                ..Default::default()
            },
            |ui| {
                egui::CentralPanel::default().show(ui, |ui| show(ui, app));
            },
        )
    }

    #[test]
    fn search_field_width_caps_on_wide_pages_and_shrinks_with_available_space() {
        // Wide desktop: the bar stays compact instead of stretching edge to edge.
        assert_eq!(search_field_width(1200.0, 0.0), SEARCH_FIELD_MAX_WIDTH);
        assert_eq!(
            search_field_width(1200.0, SEARCH_CLEAR_WIDTH),
            SEARCH_FIELD_MAX_WIDTH - SEARCH_CLEAR_WIDTH
        );
        // Narrow page / side panel open: it follows the available width.
        assert_eq!(search_field_width(320.0, 0.0), 320.0);
        assert_eq!(search_field_width(320.0, SEARCH_CLEAR_WIDTH), 290.0);
        // Extreme narrow widths keep a usable minimum.
        assert_eq!(search_field_width(80.0, 0.0), SEARCH_FIELD_MIN_WIDTH);
    }

    #[test]
    fn search_bar_stays_compact_on_wide_pages_and_shrinks_on_narrow_pages() {
        let dir = tempfile::tempdir().unwrap();
        let (mut app, _cmd_rx) = test_app(&dir);
        app.view = View::Search;

        let mut wide = run_frame_in(&mut app, 1600.0);
        let (wide_width, wide_height) = search_frame_size(&wide);
        wide.drop_without_applying_deltas();
        assert!(
            (540.0..=600.0).contains(&wide_width),
            "wide search bar must stay compact, got {wide_width}"
        );
        assert!(
            (SEARCH_ICON_PX + 4.0..=SEARCH_ICON_PX + 14.0).contains(&wide_height),
            "search bar must stay slim near the icon height (icon {SEARCH_ICON_PX}), got {wide_height}"
        );

        // Adding the clear button shrinks the field inside the same capped bar
        // and must not make it taller.
        app.search.query = "daft".to_owned();
        let mut wide_query = run_frame_in(&mut app, 1600.0);
        let (wide_query_width, wide_query_height) = search_frame_size(&wide_query);
        wide_query.drop_without_applying_deltas();
        assert!(
            (wide_query_width - wide_width).abs() <= 2.0,
            "clear button must not grow the capped bar: {wide_query_width} vs {wide_width}"
        );
        assert!(
            wide_query_height <= wide_height + 1.0,
            "clear button must not make the bar taller: {wide_query_height} vs {wide_height}"
        );

        // A narrow page gets a proportionally smaller bar that still fits.
        app.search.query.clear();
        let mut narrow = run_frame_in(&mut app, 440.0);
        let (narrow_width, narrow_height) = search_frame_size(&narrow);
        narrow.drop_without_applying_deltas();
        assert!(
            narrow_width < wide_width,
            "narrow search bar must shrink: {narrow_width} vs {wide_width}"
        );
        assert!(
            narrow_width > 200.0 && narrow_width <= 440.0,
            "narrow search bar must fit the page, got {narrow_width}"
        );
        assert!(
            (narrow_height - wide_height).abs() <= 1.0,
            "height must stay slim on narrow pages: {narrow_height} vs {wide_height}"
        );
    }

    fn track(id: u64, title: &str) -> Track {
        Track {
            id,
            title: title.to_owned(),
            duration: 125,
            artists: vec![ArtistRef {
                id: None,
                name: "Artist".to_owned(),
            }],
            ..Default::default()
        }
    }

    #[test]
    fn search_renders_hint_then_tabs_with_counts_and_tracks() {
        let dir = tempfile::tempdir().unwrap();
        let (mut app, _cmd_rx) = test_app(&dir);
        app.view = View::Search;
        app.search.tab = SearchKind::Tracks;
        app.search.query = "da".to_owned();

        let (texts, _ctx) = run_frame(&mut app);
        for expected in [
            "Search",
            "Tracks",
            "Albums",
            "Artists",
            "Playlists",
            "Type at least 2 characters to search.",
        ] {
            assert!(has(&texts, expected), "missing {expected:?} in {texts:?}");
        }
        assert!(app.search.last_searched.is_none());

        // Loaded tracks tab shows the count (from total), rows and Load more.
        app.search.last_searched = Some("da".to_owned());
        app.search.tracks = TabState {
            items: vec![track(1, "One More Time"), track(2, "Aerodynamic")],
            next: Some("/next".to_owned()),
            total: Some(12),
            loading: false,
            error: None,
            loaded: true,
        };
        app.search.albums = TabState {
            items: vec![Album {
                id: 5,
                title: "Discovery".to_owned(),
                ..Default::default()
            }],
            next: None,
            total: Some(3),
            loading: false,
            error: None,
            loaded: true,
        };
        let (texts, _ctx) = run_frame(&mut app);
        for expected in [
            "Tracks (12)",
            "Albums (3)",
            "Artists",
            "Playlists",
            "One More Time",
            "Aerodynamic",
            "Load more",
        ] {
            assert!(has(&texts, expected), "missing {expected:?} in {texts:?}");
        }
    }

    #[test]
    fn search_renders_empty_loading_error_and_load_more_states() {
        let dir = tempfile::tempdir().unwrap();
        let (mut app, _cmd_rx) = test_app(&dir);
        app.view = View::Search;
        app.search.query = "zzzz".to_owned();
        app.search.last_searched = Some("zzzz".to_owned());

        // Loading first page.
        app.search.tracks.loading = true;
        let (texts, _ctx) = run_frame(&mut app);
        assert!(has(&texts, "Loading…"), "{texts:?}");

        // Initial error + Retry.
        app.search.tracks.loading = false;
        app.search.tracks.error = Some("Could not load search results.".to_owned());
        let (texts, _ctx) = run_frame(&mut app);
        assert!(has(&texts, "Could not load search results."), "{texts:?}");
        assert!(has(&texts, "Retry"), "{texts:?}");

        // Loaded empty list -> no results message, no count yet? total None
        // falls back to items len.
        app.search.tracks = TabState {
            items: Vec::new(),
            next: None,
            total: None,
            loading: false,
            error: None,
            loaded: true,
        };
        let (texts, _ctx) = run_frame(&mut app);
        assert!(has(&texts, "No results found."), "{texts:?}");

        // Load-more error keeps rows visible with inline Retry and Load more.
        app.search.tracks = TabState {
            items: vec![track(1, "Still Visible")],
            next: Some("/next".to_owned()),
            total: Some(5),
            loading: false,
            error: Some("Could not load search results.".to_owned()),
            loaded: true,
        };
        let (texts, _ctx) = run_frame(&mut app);
        assert!(has(&texts, "Still Visible"), "{texts:?}");
        assert!(has(&texts, "Tracks (5)"), "{texts:?}");
        assert!(has(&texts, "Could not load search results."), "{texts:?}");
        assert!(has(&texts, "Retry"), "{texts:?}");
        assert!(has(&texts, "Load more"), "{texts:?}");
    }

    #[test]
    fn search_renders_albums_artists_and_playlists_rows() {
        let dir = tempfile::tempdir().unwrap();
        let (mut app, _cmd_rx) = test_app(&dir);
        app.view = View::Search;
        app.search.query = "daft".to_owned();
        app.search.last_searched = Some("daft".to_owned());

        app.search.tab = SearchKind::Albums;
        app.search.albums = TabState {
            items: vec![Album {
                id: 5,
                title: "Discovery".to_owned(),
                artist: Some(ArtistRef {
                    id: None,
                    name: "Daft Punk".to_owned(),
                }),
                ..Default::default()
            }],
            next: None,
            total: Some(1),
            loading: false,
            error: None,
            loaded: true,
        };
        let (texts, _ctx) = run_frame(&mut app);
        assert!(
            has(&texts, "Discovery") && has(&texts, "Daft Punk"),
            "{texts:?}"
        );

        app.search.tab = SearchKind::Artists;
        app.search.artists = TabState {
            items: vec![Artist {
                id: 7,
                name: "Justice".to_owned(),
                ..Default::default()
            }],
            next: None,
            total: Some(2),
            loading: false,
            error: None,
            loaded: true,
        };
        let (texts, _ctx) = run_frame(&mut app);
        assert!(
            has(&texts, "Justice") && has(&texts, "Artists (2)"),
            "{texts:?}"
        );

        app.search.tab = SearchKind::Playlists;
        app.search.playlists = TabState {
            items: vec![Playlist {
                uuid: "pl-1".to_owned(),
                title: "Fresh Mix".to_owned(),
                number_of_tracks: Some(20),
                ..Default::default()
            }],
            next: None,
            total: None,
            loading: false,
            error: None,
            loaded: true,
        };
        let (texts, _ctx) = run_frame(&mut app);
        assert!(
            has(&texts, "Fresh Mix") && has(&texts, "Playlists (1)"),
            "{texts:?}"
        );
    }

    #[test]
    fn search_focus_flag_requests_focus_once_and_debounce_starts_search() {
        let dir = tempfile::tempdir().unwrap();
        let (mut app, mut cmd_rx) = test_app(&dir);
        app.view = View::Search;
        app.search.focused = true;

        let (_texts, ctx) = run_frame(&mut app);
        assert!(!app.search.focused, "focus flag is consumed once requested");
        assert_eq!(
            ctx.memory(|memory| memory.focused()),
            Some(search_input_id()),
            "the search field receives focus"
        );

        // A due edit fires the search in the same frame and dispatches it.
        let now = Instant::now();
        app.search
            .on_text_changed("daft punk".to_owned(), now - Duration::from_millis(400));
        let (_texts, _ctx) = run_frame(&mut app);
        assert_eq!(app.search.last_searched.as_deref(), Some("daft punk"));
        assert!(app.search.tracks.loading);
        let mut requests = Vec::new();
        while let Ok(crate::api::worker::WorkerCmd::Request { req, .. }) = cmd_rx.try_recv() {
            requests.push(req);
        }
        assert!(
            requests.iter().any(|req| matches!(
                req,
                crate::api::ApiRequest::Search {
                    kind: SearchKind::Tracks,
                    query,
                    next: None,
                } if query == "daft punk"
            )),
            "the debounced search must be dispatched: {requests:?}"
        );
    }

    // ---------------------------------------------------------------------
    // CodeRabbit PR #10 fix round 1 tests
    // ---------------------------------------------------------------------

    fn drain_requests(
        cmd_rx: &mut tokio::sync::mpsc::UnboundedReceiver<crate::api::worker::WorkerCmd>,
    ) -> Vec<(u64, crate::api::ApiRequest)> {
        let mut out = Vec::new();
        while let Ok(crate::api::worker::WorkerCmd::Request { id, req }) = cmd_rx.try_recv() {
            out.push((id, req));
        }
        out
    }

    fn render_with(ctx: &egui::Context, app: &mut App) -> egui::FullOutput {
        let input = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, egui::vec2(1100.0, 800.0))),
            ..Default::default()
        };
        ctx.run_ui(input, |ui| {
            egui::CentralPanel::default().show(ui, |ui| show(ui, app));
        })
    }

    /// Locates the heart glyph painted in a Search frame (the only closed
    /// path shape in these rows) and returns its clickable center.
    fn heart_center(output: &egui::FullOutput) -> Pos2 {
        fn walk(shape: &Shape, found: &mut Option<Rect>) {
            match shape {
                Shape::Path(path) if path.points.len() >= 4 => {
                    let (mut min_x, mut max_x, mut min_y, mut max_y) = (
                        f32::INFINITY,
                        f32::NEG_INFINITY,
                        f32::INFINITY,
                        f32::NEG_INFINITY,
                    );
                    for point in &path.points {
                        min_x = min_x.min(point.x);
                        max_x = max_x.max(point.x);
                        min_y = min_y.min(point.y);
                        max_y = max_y.max(point.y);
                    }
                    let rect = Rect::from_min_max(Pos2::new(min_x, min_y), Pos2::new(max_x, max_y));
                    if rect.width() <= 30.0 && rect.height() <= 30.0 {
                        *found = Some(match *found {
                            Some(existing) => existing.union(rect),
                            None => rect,
                        });
                    }
                }
                Shape::Vec(shapes) => {
                    for shape in shapes {
                        walk(shape, found);
                    }
                }
                _ => {}
            }
        }
        let mut found = None;
        for clipped in &output.shapes {
            walk(&clipped.shape, &mut found);
        }
        found.expect("heart glyph must be painted").center()
    }

    fn click_at(ctx: &egui::Context, app: &mut App, pos: Pos2) {
        let press = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, egui::vec2(1100.0, 800.0))),
            events: vec![
                egui::Event::PointerMoved(pos),
                egui::Event::PointerButton {
                    pos,
                    button: egui::PointerButton::Primary,
                    pressed: true,
                    modifiers: egui::Modifiers::default(),
                },
            ],
            ..Default::default()
        };
        let output = ctx.run_ui(press, |ui| {
            egui::CentralPanel::default().show(ui, |ui| show(ui, app));
        });
        output.drop_without_applying_deltas();
        let release = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, egui::vec2(1100.0, 800.0))),
            events: vec![egui::Event::PointerButton {
                pos,
                button: egui::PointerButton::Primary,
                pressed: false,
                modifiers: egui::Modifiers::default(),
            }],
            ..Default::default()
        };
        let output = ctx.run_ui(release, |ui| {
            egui::CentralPanel::default().show(ui, |ui| show(ui, app));
        });
        output.drop_without_applying_deltas();
    }

    fn respond(app: &mut App, id: u64, payload: crate::api::ApiPayload) {
        app.handle_api_event(crate::api::ApiEvent::Response {
            id,
            session_generation: 1,
            result: Ok(payload),
        });
    }

    #[test]
    fn search_hearts_wait_for_membership_then_remove_existing_favorites() {
        use crate::api::{
            Album, ApiPayload, Artist, FavoriteAlbums, FavoriteArtists, FavoriteTracks,
        };
        use std::collections::HashSet;

        let dir = tempfile::tempdir().unwrap();
        let (mut app, mut cmd_rx) = test_app(&dir);
        app.open_view(View::Search);
        let preloads = drain_requests(&mut cmd_rx);
        let find = |pred: &dyn Fn(&crate::api::ApiRequest) -> bool| {
            preloads
                .iter()
                .find(|(_, req)| pred(req))
                .map(|(id, _)| *id)
                .expect("expected membership preload request")
        };
        let fav_tracks = find(&|req| matches!(req, crate::api::ApiRequest::FavoriteTracks));
        let fav_albums = find(&|req| matches!(req, crate::api::ApiRequest::FavoriteAlbums));
        let fav_artists = find(&|req| matches!(req, crate::api::ApiRequest::FavoriteArtists));

        // Tracks tab: row visible but membership unknown -> heart disabled.
        app.search.query = "daft".to_owned();
        app.search.last_searched = Some("daft".to_owned());
        app.search.tab = SearchKind::Tracks;
        app.search.tracks = TabState {
            items: vec![track(1, "One More Time")],
            next: None,
            total: Some(1),
            loading: false,
            error: None,
            loaded: true,
        };
        let ctx = egui::Context::default();
        let output = render_with(&ctx, &mut app);
        let pos = heart_center(&output);
        output.drop_without_applying_deltas();
        click_at(&ctx, &mut app, pos);
        assert!(
            drain_requests(&mut cmd_rx).is_empty(),
            "unknown track membership must keep the heart disabled (no mutation)"
        );
        assert!(app.library.favorite_track_ids.is_empty());

        // Membership arrives: heart reflects the existing favorite and the
        // first click removes it (favorite: false).
        respond(
            &mut app,
            fav_tracks,
            ApiPayload::FavoriteTracks(FavoriteTracks {
                tracks: vec![],
                member_ids: HashSet::from([1]),
            }),
        );
        assert!(app.library.loaded[0] && app.is_track_favorite(1));
        let output = render_with(&ctx, &mut app);
        let pos = heart_center(&output);
        output.drop_without_applying_deltas();
        click_at(&ctx, &mut app, pos);
        let requests = drain_requests(&mut cmd_rx);
        assert!(
            requests.iter().any(|(_, req)| matches!(
                req,
                crate::api::ApiRequest::SetFavoriteTrack {
                    track_id: 1,
                    favorite: false
                }
            )),
            "first heart click must remove the existing favorite: {requests:?}"
        );
        assert!(!app.is_track_favorite(1));

        // Albums tab: same gating, then remove existing favorite.
        app.search.albums = TabState {
            items: vec![Album {
                id: 5,
                title: "Discovery".to_owned(),
                ..Default::default()
            }],
            next: None,
            total: Some(1),
            loading: false,
            error: None,
            loaded: true,
        };
        app.select_search_tab(SearchKind::Albums);
        let output = render_with(&ctx, &mut app);
        let pos = heart_center(&output);
        output.drop_without_applying_deltas();
        click_at(&ctx, &mut app, pos);
        assert!(
            drain_requests(&mut cmd_rx).is_empty(),
            "unknown album membership must keep the heart disabled"
        );
        respond(
            &mut app,
            fav_albums,
            ApiPayload::FavoriteAlbums(FavoriteAlbums {
                albums: vec![],
                member_ids: HashSet::from([5]),
            }),
        );
        assert!(app.library.loaded[1] && app.is_album_favorite(5));
        let output = render_with(&ctx, &mut app);
        let pos = heart_center(&output);
        output.drop_without_applying_deltas();
        click_at(&ctx, &mut app, pos);
        let requests = drain_requests(&mut cmd_rx);
        assert!(
            requests.iter().any(|(_, req)| matches!(
                req,
                crate::api::ApiRequest::SetFavoriteAlbum {
                    album_id: 5,
                    favorite: false
                }
            )),
            "first album heart click must remove the existing favorite: {requests:?}"
        );

        // Artists tab: follow toggle waits for membership, then unfollows.
        app.search.artists = TabState {
            items: vec![Artist {
                id: 9,
                name: "Justice".to_owned(),
                ..Default::default()
            }],
            next: None,
            total: Some(1),
            loading: false,
            error: None,
            loaded: true,
        };
        app.select_search_tab(SearchKind::Artists);
        let output = render_with(&ctx, &mut app);
        let pos = heart_center(&output);
        output.drop_without_applying_deltas();
        click_at(&ctx, &mut app, pos);
        assert!(
            drain_requests(&mut cmd_rx).is_empty(),
            "unknown artist membership must keep the follow toggle disabled"
        );
        respond(
            &mut app,
            fav_artists,
            ApiPayload::FavoriteArtists(FavoriteArtists {
                artists: vec![],
                member_ids: HashSet::from([9]),
            }),
        );
        assert!(app.library.loaded[2] && app.is_artist_followed(9));
        let output = render_with(&ctx, &mut app);
        let pos = heart_center(&output);
        output.drop_without_applying_deltas();
        click_at(&ctx, &mut app, pos);
        let requests = drain_requests(&mut cmd_rx);
        assert!(
            requests.iter().any(|(_, req)| matches!(
                req,
                crate::api::ApiRequest::SetFollowArtist {
                    artist_id: 9,
                    follow: false
                }
            )),
            "first artist heart click must unfollow the existing follow: {requests:?}"
        );
    }

    #[test]
    fn search_playlists_show_ownership_loading_then_retryable_error() {
        let dir = tempfile::tempdir().unwrap();
        let (mut app, mut cmd_rx) = test_app(&dir);
        app.open_view(View::Search);
        let preloads = drain_requests(&mut cmd_rx);
        let ownership = preloads
            .iter()
            .find(|(_, req)| matches!(req, crate::api::ApiRequest::OwnedPlaylistIds))
            .map(|(id, _)| *id)
            .expect("ownership request dispatched on Search entry");

        app.search.query = "mix".to_owned();
        app.search.last_searched = Some("mix".to_owned());
        app.search.tab = SearchKind::Playlists;
        app.search.playlists = TabState {
            items: vec![Playlist {
                uuid: "owned-pl".to_owned(),
                title: "My Mix".to_owned(),
                playlist_type: Some("USER".to_owned()),
                ..Default::default()
            }],
            next: None,
            total: Some(1),
            loading: false,
            error: None,
            loaded: true,
        };

        // While ownership is unknown the rows render with a loading notice and
        // no further requests are issued.
        let ctx = egui::Context::default();
        let output = render_with(&ctx, &mut app);
        let texts = rendered_texts(&output);
        output.drop_without_applying_deltas();
        assert!(has(&texts, "My Mix"), "{texts:?}");
        assert!(has(&texts, "Loading…"), "{texts:?}");
        assert!(drain_requests(&mut cmd_rx).is_empty());
        assert!(!app.library.owned_ids_loaded);

        // Failure surfaces a localized banner with Retry and does not loop
        // requests on subsequent frames.
        app.handle_api_event(crate::api::ApiEvent::Response {
            id: ownership,
            session_generation: 1,
            result: Err(crate::api::ApiError::Api {
                status: 500,
                message: "boom".to_owned(),
            }),
        });
        let output = render_with(&ctx, &mut app);
        let texts = rendered_texts(&output);
        output.drop_without_applying_deltas();
        assert!(
            has(&texts, "Could not verify playlist ownership."),
            "{texts:?}"
        );
        assert!(has(&texts, "Retry"), "{texts:?}");
        assert!(
            drain_requests(&mut cmd_rx).is_empty(),
            "failed ownership lookup must wait for explicit Retry"
        );
        assert!(!app.open_search_playlist(&Playlist {
            uuid: "owned-pl".to_owned(),
            title: "My Mix".to_owned(),
            playlist_type: Some("USER".to_owned()),
            ..Default::default()
        }));
        assert_eq!(app.view, View::Search);
    }

    // ---------------------------------------------------------------------
    // CodeRabbit PR #10 fix round 2 (bounded final)
    // ---------------------------------------------------------------------

    fn text_center(output: &egui::FullOutput, needle: &str) -> Option<Pos2> {
        fn walk(shape: &Shape, needle: &str, found: &mut Option<Pos2>) {
            match shape {
                Shape::Text(text) if text.galley.text() == needle => {
                    let rect = Rect::from_min_size(text.pos, text.galley.size());
                    *found = Some(rect.center());
                }
                Shape::Vec(shapes) => {
                    for shape in shapes {
                        walk(shape, needle, found);
                    }
                }
                _ => {}
            }
        }
        let mut found = None;
        for clipped in &output.shapes {
            walk(&clipped.shape, needle, &mut found);
        }
        found
    }

    fn respond_err(app: &mut App, id: u64, error: crate::api::ApiError) {
        app.handle_api_event(crate::api::ApiEvent::Response {
            id,
            session_generation: 1,
            result: Err(error),
        });
    }

    #[test]
    fn search_membership_failure_shows_retry_and_restores_heart() {
        use crate::api::{ApiError, ApiPayload, FavoriteTracks};
        use std::collections::HashSet;

        let dir = tempfile::tempdir().unwrap();
        let (mut app, mut cmd_rx) = test_app(&dir);
        app.open_view(View::Search);
        let preloads = drain_requests(&mut cmd_rx);
        let fav_tracks = preloads
            .iter()
            .find(|(_, req)| matches!(req, crate::api::ApiRequest::FavoriteTracks))
            .map(|(id, _)| *id)
            .expect("FavoriteTracks preload request");

        app.search.query = "daft".to_owned();
        app.search.last_searched = Some("daft".to_owned());
        app.search.tab = SearchKind::Tracks;
        app.search.tracks = TabState {
            items: vec![track(1, "One More Time")],
            next: None,
            total: Some(1),
            loading: false,
            error: None,
            loaded: true,
        };
        respond_err(
            &mut app,
            fav_tracks,
            ApiError::Api {
                status: 500,
                message: "boom".to_owned(),
            },
        );
        assert!(!app.library.loaded[0]);
        assert!(app.library.errors[0].is_some());

        // Membership failure is visible in Search with a Retry action while
        // the search results remain rendered and the heart stays disabled.
        let ctx = egui::Context::default();
        let output = render_with(&ctx, &mut app);
        let texts = rendered_texts(&output);
        let retry_pos = text_center(&output, "Retry");
        output.drop_without_applying_deltas();
        let retry_pos = retry_pos.expect("membership Retry button");
        assert!(has(&texts, "Could not load your library."), "{texts:?}");
        assert!(has(&texts, "One More Time"), "{texts:?}");
        assert!(
            drain_requests(&mut cmd_rx).is_empty(),
            "membership failure must not auto-retry every frame"
        );
        let output = render_with(&ctx, &mut app);
        let heart_pos = heart_center(&output);
        output.drop_without_applying_deltas();
        click_at(&ctx, &mut app, heart_pos);
        assert!(
            drain_requests(&mut cmd_rx).is_empty(),
            "heart must stay disabled until membership is known"
        );

        // Clicking Retry requests the matching FavoriteTracks load again.
        click_at(&ctx, &mut app, retry_pos);
        let retried = drain_requests(&mut cmd_rx);
        let retry_id = retried
            .iter()
            .find(|(_, req)| matches!(req, crate::api::ApiRequest::FavoriteTracks))
            .map(|(id, _)| *id)
            .unwrap_or_else(|| panic!("Retry must reissue FavoriteTracks: {retried:?}"));

        // Successful retry hides the error, reflects the existing favorite and
        // re-enables the heart so the first click removes it.
        respond(
            &mut app,
            retry_id,
            ApiPayload::FavoriteTracks(FavoriteTracks {
                tracks: vec![],
                member_ids: HashSet::from([1]),
            }),
        );
        assert!(app.library.loaded[0] && app.is_track_favorite(1));
        assert_eq!(app.library.errors[0], None);
        let output = render_with(&ctx, &mut app);
        let texts = rendered_texts(&output);
        let heart_pos = heart_center(&output);
        output.drop_without_applying_deltas();
        assert!(
            !has(&texts, "Could not load your library."),
            "recovered membership must hide the error: {texts:?}"
        );
        click_at(&ctx, &mut app, heart_pos);
        let requests = drain_requests(&mut cmd_rx);
        assert!(
            requests.iter().any(|(_, req)| matches!(
                req,
                crate::api::ApiRequest::SetFavoriteTrack {
                    track_id: 1,
                    favorite: false
                }
            )),
            "heart must be re-enabled after membership recovery: {requests:?}"
        );
    }

    #[test]
    fn search_album_and_artist_membership_failures_retry_own_tab() {
        use crate::api::{Album, ApiError, ApiPayload, Artist, FavoriteAlbums, FavoriteArtists};
        use std::collections::HashSet;

        let dir = tempfile::tempdir().unwrap();
        let (mut app, mut cmd_rx) = test_app(&dir);
        app.open_view(View::Search);
        let preloads = drain_requests(&mut cmd_rx);
        let fav_albums = preloads
            .iter()
            .find(|(_, req)| matches!(req, crate::api::ApiRequest::FavoriteAlbums))
            .map(|(id, _)| *id)
            .expect("FavoriteAlbums preload request");
        let fav_artists = preloads
            .iter()
            .find(|(_, req)| matches!(req, crate::api::ApiRequest::FavoriteArtists))
            .map(|(id, _)| *id)
            .expect("FavoriteArtists preload request");

        app.search.query = "daft".to_owned();
        app.search.last_searched = Some("daft".to_owned());
        app.search.albums = TabState {
            items: vec![Album {
                id: 5,
                title: "Discovery".to_owned(),
                ..Default::default()
            }],
            next: None,
            total: Some(1),
            loading: false,
            error: None,
            loaded: true,
        };
        app.select_search_tab(SearchKind::Albums);
        respond_err(
            &mut app,
            fav_albums,
            ApiError::Api {
                status: 500,
                message: "boom".to_owned(),
            },
        );

        let ctx = egui::Context::default();
        let output = render_with(&ctx, &mut app);
        let texts = rendered_texts(&output);
        let retry_pos = text_center(&output, "Retry");
        output.drop_without_applying_deltas();
        let retry_pos = retry_pos.expect("albums Retry button");
        assert!(has(&texts, "Discovery"), "{texts:?}");
        assert!(has(&texts, "Could not load your library."), "{texts:?}");
        click_at(&ctx, &mut app, retry_pos);
        let retried = drain_requests(&mut cmd_rx);
        let retry_id = retried
            .iter()
            .find(|(_, req)| matches!(req, crate::api::ApiRequest::FavoriteAlbums))
            .map(|(id, _)| *id)
            .unwrap_or_else(|| panic!("Albums Retry must reissue FavoriteAlbums: {retried:?}"));
        respond(
            &mut app,
            retry_id,
            ApiPayload::FavoriteAlbums(FavoriteAlbums {
                albums: vec![],
                member_ids: HashSet::from([5]),
            }),
        );
        assert!(app.library.loaded[1] && app.is_album_favorite(5));
        let output = render_with(&ctx, &mut app);
        let texts = rendered_texts(&output);
        output.drop_without_applying_deltas();
        assert!(!has(&texts, "Could not load your library."), "{texts:?}");

        // Artists tab has its own membership error and retry.
        app.search.artists = TabState {
            items: vec![Artist {
                id: 9,
                name: "Justice".to_owned(),
                ..Default::default()
            }],
            next: None,
            total: Some(1),
            loading: false,
            error: None,
            loaded: true,
        };
        app.select_search_tab(SearchKind::Artists);
        respond_err(
            &mut app,
            fav_artists,
            ApiError::Api {
                status: 500,
                message: "boom".to_owned(),
            },
        );
        let output = render_with(&ctx, &mut app);
        let texts = rendered_texts(&output);
        let retry_pos = text_center(&output, "Retry");
        output.drop_without_applying_deltas();
        let retry_pos = retry_pos.expect("artists Retry button");
        assert!(has(&texts, "Justice"), "{texts:?}");
        assert!(has(&texts, "Could not load your library."), "{texts:?}");
        click_at(&ctx, &mut app, retry_pos);
        let retried = drain_requests(&mut cmd_rx);
        let retry_id = retried
            .iter()
            .find(|(_, req)| matches!(req, crate::api::ApiRequest::FavoriteArtists))
            .map(|(id, _)| *id)
            .unwrap_or_else(|| panic!("Artists Retry must reissue FavoriteArtists: {retried:?}"));
        respond(
            &mut app,
            retry_id,
            ApiPayload::FavoriteArtists(FavoriteArtists {
                artists: vec![],
                member_ids: HashSet::from([9]),
            }),
        );
        assert!(app.library.loaded[2] && app.is_artist_followed(9));
        let output = render_with(&ctx, &mut app);
        let texts = rendered_texts(&output);
        output.drop_without_applying_deltas();
        assert!(!has(&texts, "Could not load your library."), "{texts:?}");
    }
}
