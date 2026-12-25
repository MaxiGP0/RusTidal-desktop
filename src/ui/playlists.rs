//! Playlists list, playlist/mix detail and playlist dialogs.
//!
//! Every visible label comes from [`crate::i18n::strings`]; this module never
//! hardcodes user-facing copy.

use std::collections::HashSet;

use eframe::egui::{self, Align, CornerRadius, Layout, Margin, RichText};

use crate::api::{Playlist, PlaylistKind, Track};
use crate::app::{App, LibraryTab, PlaylistDetailState};
use crate::covers::CoverSize;
use crate::i18n::{self, Strings};
use crate::ui::controls::{self, ButtonVariant};
use crate::ui::theme;
use crate::ui::widgets::{self, TrackRowActions};

const DETAIL_COVER_PX: f32 = 200.0;
const TRACK_CONTROL_W: f32 = 32.0;
const TRACK_CONTROL_GAP: f32 = 4.0;

/// Computes the `(item_id, before_item_id)` pair sent to
/// `MovePlaylistItem` for moving `tracks[index]` one step up or down.
///
/// Tidal's `positionBefore` places the moved item immediately before the
/// anchor item (`before_item_id == None` means "move to the end"). Every item
/// involved (the moved track and any consulted anchor) must carry its
/// `playlist_item_id`.
///
/// One-step reorder semantics (corrected per review/plan-owner decision from
/// the erroneous Task 16 brief formula):
/// - moving up (`up == true`, `index > 0`): `before` is the item id of the
///   previous track (`index - 1`), placing the moved track before it;
/// - moving down (`up == false`, `index + 1 < len`): `before` is the item id of
///   the track two positions ahead (`index + 2`), or `None` (move to end) when
///   the moved track is second-to-last;
/// - out-of-range/no-op moves (up at index 0, down at the last track) and
///   missing required item ids return `None`.
///
/// `before == None` means "move to the end", so callers must only use this
/// down move from the second-to-last row when the loaded tracks are the whole
/// playlist (`next.is_none()`); with a continuation page the anchor at
/// `index + 2` is simply not loaded yet (the UI disables that button and
/// `App::move_playlist_track` refuses it defensively).
pub fn move_targets(tracks: &[Track], index: usize, up: bool) -> Option<(String, Option<String>)> {
    let item_id = tracks.get(index)?.playlist_item_id.clone()?;
    if up {
        if index == 0 {
            return None;
        }
        let before = tracks.get(index - 1)?.playlist_item_id.clone()?;
        Some((item_id, Some(before)))
    } else {
        if index + 1 >= tracks.len() {
            return None;
        }
        let before = match tracks.get(index + 2) {
            Some(anchor) => Some(anchor.playlist_item_id.clone()?),
            None => None,
        };
        Some((item_id, before))
    }
}

// ---------------------------------------------------------------------------
// Shared helpers
// ---------------------------------------------------------------------------

fn kind_label(kind: PlaylistKind, s: &'static Strings) -> &'static str {
    match kind {
        PlaylistKind::Yours => s.owned,
        PlaylistKind::Tidal => s.tab_tidal,
        PlaylistKind::Mix => s.mix,
        PlaylistKind::User | PlaylistKind::Other => s.saved,
    }
}

fn primary_button_response(ui: &mut egui::Ui, label: &str, enabled: bool) -> egui::Response {
    controls::button(ui, label, ButtonVariant::Primary, enabled)
}

fn primary_button(ui: &mut egui::Ui, label: &str, enabled: bool) -> bool {
    primary_button_response(ui, label, enabled).clicked()
}

fn secondary_button_response(ui: &mut egui::Ui, label: &str, enabled: bool) -> egui::Response {
    controls::button(ui, label, ButtonVariant::Secondary, enabled)
}

fn secondary_button(ui: &mut egui::Ui, label: &str, enabled: bool) -> bool {
    secondary_button_response(ui, label, enabled).clicked()
}

fn menu_item(ui: &mut egui::Ui, label: &str, enabled: bool) -> bool {
    controls::small_button(ui, label, ButtonVariant::Ghost, enabled).clicked()
}

fn loading_state(ui: &mut egui::Ui, s: &'static Strings) {
    widgets::loading_state(ui, s.common_loading);
}

fn empty_message(ui: &mut egui::Ui, message: &str) {
    widgets::empty_state(ui, widgets::EmptyIcon::Playlist, message);
}

fn error_state(ui: &mut egui::Ui, message: &str, retry_label: &str, on_retry: impl FnOnce()) {
    widgets::error_state(ui, message, retry_label, on_retry);
}

fn inline_error(ui: &mut egui::Ui, message: &str, retry_label: &str, on_retry: impl FnOnce()) {
    widgets::error_banner(ui, message, retry_label, on_retry);
}

// ---------------------------------------------------------------------------
// Playlists list view (`View::Playlists`)
// ---------------------------------------------------------------------------

/// Paints the Playlists list view: header with "New playlist", loading/error
/// states with Retry, and Owned / Saved / From Tidal sections built from the
/// shared Library playlists snapshot + ownership ids.
pub fn show(ui: &mut egui::Ui, app: &mut App) {
    let s = i18n::strings(app.lang);
    let index = LibraryTab::Playlists.index();
    if !app.library.loaded[index]
        && !app.library.loading[index]
        && app.library.errors[index].is_none()
    {
        app.load_library_tab(LibraryTab::Playlists);
    }

    ui.horizontal(|ui| {
        widgets::page_title(ui, s.nav_playlists);
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            if primary_button(ui, s.playlists_new, true) {
                app.open_create_playlist_dialog();
            }
        });
    });
    ui.add_space(16.0);

    if app.library.loading[index] && !app.library.loaded[index] {
        loading_state(ui, s);
        return;
    }
    if !app.library.loaded[index] {
        if let Some(message) = app.library.errors[index].clone() {
            error_state(ui, &message, s.common_retry, || {
                app.retry_library_tab(LibraryTab::Playlists);
            });
        } else {
            loading_state(ui, s);
        }
        return;
    }
    if let Some(message) = app.library.errors[index].clone() {
        inline_error(ui, &message, s.common_retry, || {
            app.retry_library_tab(LibraryTab::Playlists);
        });
        ui.add_space(10.0);
    }

    let owned_ids = app.library.owned_ids.clone();
    // Owned ids missing from the collection still appear (minimal placeholder)
    // so ownership is never hidden; duplicates are dropped.
    let mut playlists = app.library.playlists.clone();
    for id in &owned_ids {
        if !playlists.iter().any(|playlist| playlist.uuid == *id) {
            playlists.push(Playlist {
                uuid: id.clone(),
                title: String::new(),
                playlist_type: Some("USER".to_owned()),
                ..Playlist::default()
            });
        }
    }
    let mut seen: HashSet<String> = HashSet::new();
    playlists.retain(|playlist| !playlist.uuid.is_empty() && seen.insert(playlist.uuid.clone()));

    let mut yours = Vec::new();
    let mut saved = Vec::new();
    let mut tidal = Vec::new();
    for mut playlist in playlists {
        if playlist.title.trim().is_empty() {
            playlist.title = s.playlist_untitled.to_owned();
        }
        match playlist.kind(&owned_ids) {
            PlaylistKind::Yours => yours.push(playlist),
            PlaylistKind::Tidal => tidal.push(playlist),
            PlaylistKind::User | PlaylistKind::Mix | PlaylistKind::Other => saved.push(playlist),
        }
    }
    let total = yours.len() + saved.len() + tidal.len();

    egui::ScrollArea::vertical()
        .auto_shrink([false, false])
        .show(ui, |ui| {
            if total == 0 {
                empty_message(ui, s.playlists_empty);
                return;
            }
            for (header, group) in [(s.owned, &yours), (s.saved, &saved), (s.tab_tidal, &tidal)] {
                if group.is_empty() {
                    continue;
                }
                widgets::section_header(ui, header);
                ui.add_space(4.0);
                for playlist in group {
                    let kind = playlist.kind(&app.library.owned_ids);
                    if widgets::show_playlist_row_with_kind(ui, app, playlist, kind_label(kind, s))
                    {
                        let kind = playlist.kind(&app.library.owned_ids);
                        app.open_playlist(playlist.uuid.clone(), kind, playlist.title.clone());
                    }
                }
                ui.add_space(14.0);
            }
        });
}

// ---------------------------------------------------------------------------
// Playlist / Mix detail view (`View::Playlist`)
// ---------------------------------------------------------------------------

/// Paints the playlist/mix detail view for `uuid`. A Mix never offers
/// Save/Unsave, Rename, Delete or per-track editing.
pub fn show_detail(
    ui: &mut egui::Ui,
    app: &mut App,
    uuid: String,
    kind: PlaylistKind,
    title: String,
) {
    if app.playlist_detail.uuid != uuid {
        app.open_playlist(uuid.clone(), kind, title.clone());
    }
    let s = i18n::strings(app.lang);
    let state = app.playlist_detail.clone();
    let display_title = if !state.title.trim().is_empty() {
        state.title.clone()
    } else if !title.trim().is_empty() {
        title.clone()
    } else {
        s.playlist_untitled.to_owned()
    };
    egui::ScrollArea::vertical()
        .auto_shrink([false, false])
        .show(ui, |ui| {
            detail_header(ui, app, &uuid, kind, &display_title, &state, s);
            ui.add_space(12.0);
            if kind != PlaylistKind::Mix && !state.owned {
                membership_banner(ui, app, s);
            }
            tracks_section(ui, app, &uuid, kind, &display_title, &state, s);
            ui.add_space(16.0);
        });
}

fn detail_header(
    ui: &mut egui::Ui,
    app: &mut App,
    uuid: &str,
    kind: PlaylistKind,
    title: &str,
    state: &PlaylistDetailState,
    s: &'static Strings,
) {
    let palette = app.palette_for_cover(state.cover.as_deref(), CoverSize::Large);
    widgets::hero_frame_with_palette(palette.as_ref()).show(ui, |ui| {
        ui.set_min_width(ui.available_width());
        let compact = ui.available_width() < 560.0;
        let cover_px = if compact { 132.0 } else { DETAIL_COVER_PX };
        let title_size = if compact { 24.0 } else { 30.0 };
        let info = |ui: &mut egui::Ui, app: &mut App| {
            egui::Frame::new()
                .fill(theme::ACCENT_SOFT)
                .corner_radius(CornerRadius::same(6))
                .inner_margin(egui::Margin::symmetric(7, 2))
                .show(ui, |ui| {
                    ui.label(
                        RichText::new(kind_label(kind, s))
                            .font(theme::semibold(10.5))
                            .color(theme::ACCENT),
                    );
                });
            ui.add_space(6.0);
            ui.add(
                egui::Label::new(
                    RichText::new(title)
                        .font(theme::semibold(title_size))
                        .color(theme::TEXT),
                )
                .wrap(),
            );
            ui.add_space(4.0);
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing.x = 6.0;
                let count = state.total.max(state.tracks.len() as u32);
                ui.label(
                    RichText::new(s.library_track_count.replace("{count}", &count.to_string()))
                        .font(theme::regular(12.5))
                        .color(theme::TEXT_SECONDARY),
                );
            });
            if let Some(description) = state
                .description
                .as_deref()
                .map(str::trim)
                .filter(|description| !description.is_empty())
            {
                ui.add_space(6.0);
                ui.add(
                    egui::Label::new(
                        RichText::new(description)
                            .font(theme::regular(13.0))
                            .color(theme::TEXT_SECONDARY),
                    )
                    .wrap(),
                );
            }
            ui.add_space(12.0);
            let has_tracks = !state.tracks.is_empty();
            let incomplete = state.pagination_incomplete;
            let stale = !incomplete && app.playlist_tracks_is_stale(uuid);
            let fresh = !incomplete && !stale;
            let draining = app.playlist_drain_in_progress(uuid);
            let can_act = has_tracks && fresh && !draining;
            let auto_hint = (can_act && state.next.is_some()).then_some(s.playlist_load_rest_hint);
            let blocked_hint = (has_tracks && !fresh).then_some(if incomplete {
                s.playlist_pagination_incomplete_hint
            } else {
                s.playlist_playback_incomplete_hint
            });
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing.x = 8.0;
                ui.spacing_mut().item_spacing.y = 8.0;
                let play = primary_button_response(ui, s.play, can_act);
                let play = match auto_hint {
                    Some(hint) => play.on_hover_text(hint),
                    None => match blocked_hint {
                        Some(hint) => play.on_disabled_hover_text(hint),
                        None => play,
                    },
                };
                if play.clicked() {
                    app.request_playlist_play(0, false);
                }
                let shuffle = secondary_button_response(ui, s.shuffle, can_act);
                let shuffle = match auto_hint {
                    Some(hint) => shuffle.on_hover_text(hint),
                    None => match blocked_hint {
                        Some(hint) => shuffle.on_disabled_hover_text(hint),
                        None => shuffle,
                    },
                };
                if shuffle.clicked() {
                    app.request_playlist_play(0, true);
                }
                // Downloading loads any remaining pages first too, so a
                // partial snapshot can never download the wrong collection.
                let download_hint = (has_tracks && !fresh).then_some(if incomplete {
                    s.playlist_pagination_incomplete_hint
                } else {
                    s.download_playlist_incomplete_hint
                });
                let download = secondary_button_response(ui, s.download, can_act);
                let download = match auto_hint {
                    Some(hint) => download.on_hover_text(hint),
                    None => match download_hint {
                        Some(hint) => download.on_disabled_hover_text(hint),
                        None => download,
                    },
                };
                if download.clicked() {
                    app.request_playlist_download();
                }
                if draining {
                    ui.spinner();
                    ui.label(
                        RichText::new(s.playlist_loading_remaining)
                            .font(theme::regular(12.0))
                            .color(theme::TEXT_SECONDARY),
                    );
                }
                let owned = state.owned || kind == PlaylistKind::Yours;
                if kind != PlaylistKind::Mix && !owned {
                    let known = app.playlist_saved_known(uuid);
                    let label = if state.saved { s.unsave } else { s.save };
                    if secondary_button(ui, label, known) {
                        app.set_playlist_saved(uuid.to_owned(), !state.saved);
                    }
                }
                let response =
                    controls::icon_glyph_button(ui, "⋯", 30.0, true).on_hover_text(s.more_actions);
                egui::Popup::menu(&response).show(|ui| {
                    detail_overflow_menu(ui, app, uuid, kind, state, s);
                });
            });
        };
        if compact {
            widgets::show_cover(
                ui,
                app,
                state.cover.as_deref(),
                CoverSize::Large,
                cover_px,
                f32::from(theme::RADIUS_LG),
            );
            ui.add_space(12.0);
            ui.vertical(|ui| {
                ui.set_max_width(ui.available_width());
                info(ui, app);
            });
        } else {
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 20.0;
                widgets::show_cover(
                    ui,
                    app,
                    state.cover.as_deref(),
                    CoverSize::Large,
                    cover_px,
                    f32::from(theme::RADIUS_LG),
                );
                ui.vertical(|ui| {
                    ui.set_max_width(ui.available_width());
                    info(ui, app);
                });
            });
        }
    });
}

fn detail_overflow_menu(
    ui: &mut egui::Ui,
    app: &mut App,
    uuid: &str,
    kind: PlaylistKind,
    state: &PlaylistDetailState,
    s: &'static Strings,
) {
    let has_tracks = !state.tracks.is_empty();
    let incomplete = state.pagination_incomplete;
    let stale = !incomplete && app.playlist_tracks_is_stale(uuid);
    let fresh = !incomplete && !stale;
    let draining = app.playlist_drain_in_progress(uuid);
    let add_all_enabled = has_tracks && fresh && !draining;
    let add_all =
        controls::small_button(ui, s.add_all_queue, ButtonVariant::Ghost, add_all_enabled);
    let add_all = if add_all_enabled && state.next.is_some() {
        add_all.on_hover_text(s.playlist_load_rest_hint)
    } else if !add_all_enabled && has_tracks && !draining && !fresh {
        add_all.on_disabled_hover_text(if incomplete {
            s.playlist_pagination_incomplete_hint
        } else {
            s.add_all_queue_incomplete_hint
        })
    } else {
        add_all
    };
    if add_all.clicked() {
        app.request_playlist_add_all_to_queue();
        ui.close();
    }
    if kind != PlaylistKind::Mix && menu_item(ui, s.copy_link, true) {
        ui.ctx()
            .copy_text(format!("https://tidal.com/browse/playlist/{uuid}"));
        app.toast(crate::ui::toast::ToastLevel::Info, s.link_copied);
        ui.close();
    }
    if state.owned && kind != PlaylistKind::Mix {
        ui.separator();
        if menu_item(ui, s.rename, true) {
            app.open_rename_playlist_dialog(uuid, &state.title);
            ui.close();
        }
        if menu_item(ui, s.delete, true) {
            app.open_delete_playlist_dialog(uuid, &state.title);
            ui.close();
        }
    }
}

fn membership_banner(ui: &mut egui::Ui, app: &mut App, s: &'static Strings) {
    let index = LibraryTab::Playlists.index();
    if app.library.loading[index] {
        return;
    }
    let Some(message) = app.library.errors[index].clone() else {
        return;
    };
    inline_error(ui, &message, s.common_retry, || {
        app.retry_library_tab(LibraryTab::Playlists);
    });
    ui.add_space(8.0);
}

fn tracks_section(
    ui: &mut egui::Ui,
    app: &mut App,
    uuid: &str,
    kind: PlaylistKind,
    title: &str,
    state: &PlaylistDetailState,
    s: &'static Strings,
) {
    if let Some(message) = state.error.clone() {
        if state.tracks.is_empty() {
            error_state(ui, &message, s.common_retry, || {
                app.open_playlist(uuid.to_owned(), kind, title.to_owned());
            });
            return;
        }
        inline_error(ui, &message, s.common_retry, || {
            app.open_playlist(uuid.to_owned(), kind, title.to_owned());
        });
        ui.add_space(8.0);
    }
    if state.tracks.is_empty() {
        if state.loading {
            loading_state(ui, s);
        } else if state.error.is_none() {
            empty_message(ui, s.playlist_empty);
        }
        return;
    }

    let tracks = state.tracks.clone();
    let editable = state.owned && kind != PlaylistKind::Mix;
    let incomplete = state.pagination_incomplete;
    let stale = !incomplete && app.playlist_tracks_is_stale(uuid);
    let fresh = !incomplete && !stale;
    let draining = app.playlist_drain_in_progress(uuid);
    let can_activate = fresh && !draining;
    let move_busy = app.playlist_move_busy() || !fresh;
    for (index, track) in tracks.iter().enumerate() {
        let ordinal = widgets::track_duplicate_ordinal(&tracks, index);
        if editable {
            let activated = ui
                .horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = TRACK_CONTROL_GAP;
                    let controls_w =
                        3.0 * TRACK_CONTROL_W + 2.0 * TRACK_CONTROL_GAP + TRACK_CONTROL_GAP;
                    let row_w = (ui.available_width() - controls_w).max(160.0);
                    let mut activated = false;
                    ui.allocate_ui_with_layout(
                        egui::vec2(row_w, 56.0),
                        Layout::left_to_right(Align::Center),
                        |ui| {
                            activated = widgets::show_track_row(
                                ui,
                                app,
                                track,
                                Some(index as u32 + 1),
                                TrackRowActions {
                                    play_on_double_click: false,
                                    duplicate_ordinal: ordinal,
                                },
                            );
                        },
                    );
                    let button = |ui: &mut egui::Ui, label: &str, enabled: bool, tip: &str| {
                        controls::icon_glyph_button(ui, label, TRACK_CONTROL_W, enabled)
                            .on_hover_text(tip)
                            .clicked()
                    };
                    if button(ui, "↑", !move_busy && index > 0, s.move_up) {
                        app.move_playlist_track(uuid.to_owned(), index, true);
                    }
                    let down_enabled = !move_busy
                        && index + 1 < tracks.len()
                        && !(state.next.is_some() && index + 2 >= tracks.len());
                    if button(ui, "↓", down_enabled, s.move_down) {
                        app.move_playlist_track(uuid.to_owned(), index, false);
                    }
                    if button(ui, "✕", !move_busy, s.remove_track) {
                        app.remove_track_from_playlist(uuid.to_owned(), track);
                    }
                    activated
                })
                .inner;
            if activated && can_activate {
                app.request_playlist_play(index, false);
            }
        } else {
            let activated = widgets::show_track_row(
                ui,
                app,
                track,
                Some(index as u32 + 1),
                TrackRowActions {
                    play_on_double_click: false,
                    duplicate_ordinal: ordinal,
                },
            );
            if activated && can_activate {
                app.request_playlist_play(index, false);
            }
        }
    }

    if state.loading_more || state.next.is_some() {
        ui.add_space(8.0);
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 8.0;
            if state.loading_more {
                ui.spinner();
            }
            let enabled = !state.loading_more
                && state.next.is_some()
                && !app.playlist_detail.loading
                && !app.playlist_move_busy()
                && !app.playlist_tracks_is_stale(uuid);
            if secondary_button(ui, s.load_more, enabled) {
                app.load_more_playlist_tracks();
            }
        });
    }
}

// ---------------------------------------------------------------------------
// Create / Rename / Delete dialogs
// ---------------------------------------------------------------------------

/// Renders the global playlist dialogs (create, rename, delete confirmation)
/// when their state is open. Called once per frame from `ui::show`.
pub fn show_dialogs(ctx: &egui::Context, app: &mut App) {
    show_create_dialog(ctx, app);
    show_rename_dialog(ctx, app);
    show_delete_dialog(ctx, app);
}

fn dialog_button(ui: &mut egui::Ui, label: &str, variant: ButtonVariant) -> bool {
    controls::button(ui, label, variant, true).clicked()
}

fn show_create_dialog(ctx: &egui::Context, app: &mut App) {
    if !app.playlist_dialogs.create_open {
        return;
    }
    let s = i18n::strings(app.lang);
    let mut submit = false;
    let mut cancel = false;
    let modal = egui::Modal::new(egui::Id::unique("playlist_create_modal"))
        .frame(widgets::modal_frame())
        .backdrop_color(theme::SCRIM)
        .show(ctx, |ui| {
            ui.set_width(360.0);
            ui.label(
                RichText::new(s.playlists_new)
                    .font(theme::semibold(19.0))
                    .color(theme::TEXT),
            );
            ui.add_space(10.0);
            ui.label(
                RichText::new(s.playlist_name)
                    .font(theme::regular(12.5))
                    .color(theme::TEXT_SECONDARY),
            );
            ui.add_space(4.0);
            let response = ui.add(
                egui::TextEdit::singleline(&mut app.playlist_dialogs.create_name)
                    .hint_text(s.playlist_name)
                    .desired_width(f32::INFINITY)
                    .margin(Margin::symmetric(10, 7)),
            );
            if app.playlist_dialogs.create_focus {
                response.request_focus();
                app.playlist_dialogs.create_focus = false;
            }
            let enter =
                response.lost_focus() && ui.input(|input| input.key_pressed(egui::Key::Enter));
            ui.add_space(14.0);
            ui.horizontal(|ui| {
                let valid = !app.playlist_dialogs.create_name.trim().is_empty();
                if primary_button(ui, s.create, valid) || (enter && valid) {
                    submit = true;
                }
                if controls::button(ui, s.common_cancel, ButtonVariant::Secondary, true).clicked() {
                    cancel = true;
                }
            });
        });
    if submit {
        let name = app.playlist_dialogs.create_name.clone();
        app.create_playlist(name, None);
        app.close_create_playlist_dialog();
    } else if cancel || modal.should_close() {
        app.close_create_playlist_dialog();
    }
}

fn show_rename_dialog(ctx: &egui::Context, app: &mut App) {
    if app.playlist_dialogs.rename.is_none() {
        return;
    }
    let s = i18n::strings(app.lang);
    let mut submit = false;
    let mut cancel = false;
    let modal = egui::Modal::new(egui::Id::unique("playlist_rename_modal"))
        .frame(widgets::modal_frame())
        .backdrop_color(theme::SCRIM)
        .show(ctx, |ui| {
            ui.set_width(360.0);
            ui.label(
                RichText::new(s.rename_playlist_title)
                    .font(theme::semibold(19.0))
                    .color(theme::TEXT),
            );
            ui.add_space(10.0);
            let Some(dialog) = app.playlist_dialogs.rename.as_mut() else {
                return;
            };
            ui.label(
                RichText::new(s.playlist_name)
                    .font(theme::regular(12.5))
                    .color(theme::TEXT_SECONDARY),
            );
            ui.add_space(4.0);
            let response = ui.add(
                egui::TextEdit::singleline(&mut dialog.name)
                    .hint_text(s.playlist_name)
                    .desired_width(f32::INFINITY)
                    .margin(Margin::symmetric(10, 7)),
            );
            let enter =
                response.lost_focus() && ui.input(|input| input.key_pressed(egui::Key::Enter));
            let valid = !dialog.name.trim().is_empty();
            ui.add_space(14.0);
            ui.horizontal(|ui| {
                if primary_button(ui, s.rename, valid) || (enter && valid) {
                    submit = true;
                }
                if controls::button(ui, s.common_cancel, ButtonVariant::Secondary, true).clicked() {
                    cancel = true;
                }
            });
        });
    if submit {
        if let Some(dialog) = app.playlist_dialogs.rename.clone() {
            let valid = !dialog.name.trim().is_empty();
            app.rename_playlist(dialog.uuid, dialog.name);
            if valid {
                app.close_rename_playlist_dialog();
            }
            // Empty drafts keep the dialog open after the validation toast.
        }
    } else if cancel || modal.should_close() {
        app.close_rename_playlist_dialog();
    }
}

fn show_delete_dialog(ctx: &egui::Context, app: &mut App) {
    let Some(dialog) = app.playlist_dialogs.delete.clone() else {
        return;
    };
    let s = i18n::strings(app.lang);
    let mut confirm = false;
    let mut cancel = false;
    let modal = egui::Modal::new(egui::Id::unique("playlist_delete_modal"))
        .frame(widgets::modal_frame())
        .backdrop_color(theme::SCRIM)
        .show(ctx, |ui| {
            ui.set_width(380.0);
            ui.label(
                RichText::new(s.delete_playlist_title)
                    .font(theme::semibold(19.0))
                    .color(theme::TEXT),
            );
            ui.add_space(8.0);
            let title = if dialog.title.trim().is_empty() {
                s.playlist_untitled
            } else {
                dialog.title.as_str()
            };
            ui.add(
                egui::Label::new(
                    RichText::new(s.delete_confirm.replace("{title}", title))
                        .font(theme::regular(13.5))
                        .color(theme::TEXT_SECONDARY),
                )
                .wrap(),
            );
            ui.add_space(14.0);
            ui.horizontal(|ui| {
                if dialog_button(ui, s.delete, ButtonVariant::Danger) {
                    confirm = true;
                }
                if controls::button(ui, s.common_cancel, ButtonVariant::Secondary, true).clicked() {
                    cancel = true;
                }
            });
        });
    if confirm {
        app.close_delete_playlist_dialog();
        app.delete_playlist(dialog.uuid);
    } else if cancel || modal.should_close() {
        app.close_delete_playlist_dialog();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use eframe::egui::{Event, Key, Modifiers, PointerButton, Pos2, Rect, Shape};

    use crate::api::worker::WorkerCmd;
    use crate::api::{ApiRequest, ArtistRef};
    use crate::app::{LoginUiState, View};
    use crate::config::{APP_DIR, Config, ConfigWriter, Paths};
    use crate::i18n::Language;

    fn signed_in_config() -> Config {
        Config {
            access_token: Some("access".to_owned()),
            refresh_token: Some("refresh".to_owned()),
            expires_at: Some("2030-01-01T00:00:00Z".to_owned()),
            user_id: Some(1),
            ..Config::default()
        }
    }

    fn test_app(dir: &tempfile::TempDir) -> (App, tokio::sync::mpsc::UnboundedReceiver<WorkerCmd>) {
        let paths = Paths::at(
            dir.path().join("roaming").join(APP_DIR),
            dir.path().join("local").join(APP_DIR),
        );
        let (cmds, cmd_rx) = tokio::sync::mpsc::unbounded_channel();
        let (_event_tx, api_rx) = tokio::sync::mpsc::unbounded_channel();
        let writer = ConfigWriter::spawn(paths.clone());
        let app = App::new_for_tests(
            paths,
            signed_in_config(),
            Language::En,
            crate::api::ApiHandle { cmds },
            api_rx,
            writer,
            LoginUiState::Idle,
        );
        (app, cmd_rx)
    }

    fn requests_since(
        rx: &mut tokio::sync::mpsc::UnboundedReceiver<WorkerCmd>,
    ) -> Vec<(u64, ApiRequest)> {
        let mut out = Vec::new();
        while let Ok(WorkerCmd::Request { id, req }) = rx.try_recv() {
            out.push((id, req));
        }
        out
    }

    fn screen_input(events: Vec<Event>) -> egui::RawInput {
        egui::RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, egui::vec2(1100.0, 820.0))),
            events,
            ..Default::default()
        }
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

    fn text_center(output: &egui::FullOutput, needle: &str) -> Option<Pos2> {
        fn walk(shape: &Shape, needle: &str, out: &mut Option<Pos2>) {
            match shape {
                Shape::Text(text) => {
                    if out.is_none() && text.galley.text() == needle {
                        *out = Some(text.pos + text.galley.size() / 2.0);
                    }
                }
                Shape::Vec(shapes) => {
                    for shape in shapes {
                        walk(shape, needle, out);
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

    fn has(texts: &[String], needle: &str) -> bool {
        texts.iter().any(|text| text == needle)
    }

    fn has_containing(texts: &[String], needle: &str) -> bool {
        texts.iter().any(|text| text.contains(needle))
    }

    fn run_frame(
        ctx: &egui::Context,
        input: egui::RawInput,
        app: &mut App,
        draw: &dyn Fn(&mut egui::Ui, &mut App),
    ) -> egui::FullOutput {
        ctx.run_ui(input, |ui| {
            egui::CentralPanel::default().show(ui, |ui| {
                draw(ui, app);
            });
            show_dialogs(ui.ctx(), app);
        })
    }

    fn run_texts(
        ctx: &egui::Context,
        app: &mut App,
        draw: &dyn Fn(&mut egui::Ui, &mut App),
    ) -> Vec<String> {
        let output = run_frame(ctx, screen_input(vec![]), app, draw);
        let texts = rendered_texts(&output);
        output.drop_without_applying_deltas();
        texts
    }

    fn input_at(events: Vec<Event>, time: f64) -> egui::RawInput {
        egui::RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, egui::vec2(1100.0, 820.0))),
            time: Some(time),
            events,
            ..Default::default()
        }
    }

    fn double_click_at(
        ctx: &egui::Context,
        app: &mut App,
        pos: Pos2,
        draw: &dyn Fn(&mut egui::Ui, &mut App),
    ) -> egui::FullOutput {
        let steps = [(0.0, true), (0.02, false), (0.09, true), (0.11, false)];
        let base = 1.0;
        for (index, (dt, pressed)) in steps.into_iter().enumerate() {
            let input = input_at(
                vec![
                    Event::PointerMoved(pos),
                    Event::PointerButton {
                        pos,
                        button: PointerButton::Primary,
                        pressed,
                        modifiers: Modifiers::default(),
                    },
                ],
                base + dt,
            );
            let out = run_frame(ctx, input, app, draw);
            if index + 1 == steps.len() {
                return out;
            }
            out.drop_without_applying_deltas();
        }
        unreachable!("double click sequence always returns on its last frame")
    }

    /// Double-clicks a track row's left padding (outside the selectable text
    /// children) using its rendered index label to locate the row vertically.
    fn row_double_click(
        ctx: &egui::Context,
        app: &mut App,
        row_number: u32,
        draw: &dyn Fn(&mut egui::Ui, &mut App),
    ) -> egui::FullOutput {
        let output = run_frame(ctx, screen_input(vec![]), app, draw);
        let label = row_number.to_string();
        let index_center = text_center(&output, &label).unwrap_or_else(|| {
            panic!(
                "row index {label:?} not rendered; texts: {:?}",
                rendered_texts(&output)
            )
        });
        output.drop_without_applying_deltas();
        let pos = Pos2::new(index_center.x - 30.0, index_center.y);
        double_click_at(ctx, app, pos, draw)
    }

    fn click_label(
        ctx: &egui::Context,
        app: &mut App,
        label: &str,
        draw: &dyn Fn(&mut egui::Ui, &mut App),
    ) -> egui::FullOutput {
        let output = run_frame(ctx, screen_input(vec![]), app, draw);
        let pos = text_center(&output, label).unwrap_or_else(|| {
            panic!(
                "label {label:?} not rendered; texts: {:?}",
                rendered_texts(&output)
            )
        });
        output.drop_without_applying_deltas();
        let press = screen_input(vec![
            Event::PointerMoved(pos),
            Event::PointerButton {
                pos,
                button: PointerButton::Primary,
                pressed: true,
                modifiers: Modifiers::default(),
            },
        ]);
        run_frame(ctx, press, app, draw).drop_without_applying_deltas();
        let release = screen_input(vec![Event::PointerButton {
            pos,
            button: PointerButton::Primary,
            pressed: false,
            modifiers: Modifiers::default(),
        }]);
        run_frame(ctx, release, app, draw)
    }

    fn library_playlist(uuid: &str, title: &str, kind: &str, tracks: Option<u32>) -> Playlist {
        Playlist {
            uuid: uuid.to_owned(),
            title: title.to_owned(),
            number_of_tracks: tracks,
            playlist_type: Some(kind.to_owned()),
            ..Playlist::default()
        }
    }

    fn detail_track(id: u64, title: &str, item: Option<&str>) -> Track {
        Track {
            id,
            title: title.to_owned(),
            duration: 125,
            artists: vec![ArtistRef {
                id: Some(7),
                name: "Band".to_owned(),
            }],
            playlist_item_id: item.map(str::to_owned),
            ..Track::default()
        }
    }

    fn loaded_library(app: &mut App) {
        app.library.loaded[LibraryTab::Playlists.index()] = true;
        app.library.owned_ids_loaded = true;
    }

    fn detail_state(uuid: &str, kind: PlaylistKind) -> PlaylistDetailState {
        PlaylistDetailState {
            uuid: uuid.to_owned(),
            kind: Some(kind),
            title: "Road Trip".to_owned(),
            description: Some("Windows down".to_owned()),
            total: 2,
            tracks: vec![
                detail_track(1, "First Song", Some("item-1")),
                detail_track(2, "Second Song", Some("item-2")),
            ],
            next: Some("/next-page".to_owned()),
            pagination_incomplete: false,
            loading: false,
            loading_more: false,
            error: None,
            owned: false,
            saved: false,
            cover: None,
        }
    }

    fn track(id: u64, item: Option<&str>) -> Track {
        Track {
            id,
            title: format!("Track {id}"),
            playlist_item_id: item.map(str::to_owned),
            ..Track::default()
        }
    }

    fn sample_tracks() -> Vec<Track> {
        vec![
            track(1, Some("item-a")),
            track(2, Some("item-b")),
            track(3, Some("item-c")),
            track(4, Some("item-d")),
        ]
    }

    #[test]
    fn move_before_item_id_is_previous_item_when_moving_up_and_none_semantics() {
        // Tidal `positionBefore` semantics: place the moved item immediately
        // before the anchor item (`None` = move to the end).
        // [A, B, C, D]
        let tracks = sample_tracks();

        // Moving up: anchor is the previous item (index - 1).
        // Move C (idx 2) before B → [A, C, B, D].
        assert_eq!(
            move_targets(&tracks, 2, true),
            Some(("item-c".to_owned(), Some("item-b".to_owned())))
        );
        // Move B (idx 1) before A → [B, A, C, D].
        assert_eq!(
            move_targets(&tracks, 1, true),
            Some(("item-b".to_owned(), Some("item-a".to_owned())))
        );
        assert_eq!(
            move_targets(&tracks, 3, true),
            Some(("item-d".to_owned(), Some("item-c".to_owned())))
        );
        assert_eq!(
            move_targets(&tracks, 0, true),
            None,
            "the first track cannot move up"
        );

        // Moving down: anchor is the item after the next one (index + 2), or
        // None (move to end) when the moved track is second-to-last.
        // Move A (idx 0) before C → [B, A, C, D].
        assert_eq!(
            move_targets(&tracks, 0, false),
            Some(("item-a".to_owned(), Some("item-c".to_owned())))
        );
        // Move B (idx 1) before D → [A, C, B, D].
        assert_eq!(
            move_targets(&tracks, 1, false),
            Some(("item-b".to_owned(), Some("item-d".to_owned())))
        );
        // Move C (idx 2) to the end → [A, B, D, C].
        assert_eq!(
            move_targets(&tracks, 2, false),
            Some(("item-c".to_owned(), None))
        );
        assert_eq!(
            move_targets(&tracks, 3, false),
            None,
            "the last track cannot move down"
        );

        // Three-item list [A, B, C]: A down before C; B down to the end.
        let three = &tracks[..3];
        assert_eq!(
            move_targets(three, 0, false),
            Some(("item-a".to_owned(), Some("item-c".to_owned())))
        );
        assert_eq!(
            move_targets(three, 1, false),
            Some(("item-b".to_owned(), None))
        );
        assert_eq!(move_targets(three, 2, false), None);
        assert_eq!(
            move_targets(three, 1, true),
            Some(("item-b".to_owned(), Some("item-a".to_owned())))
        );

        // Two-item list [A, B].
        let two = &tracks[..2];
        assert_eq!(
            move_targets(two, 0, false),
            Some(("item-a".to_owned(), None))
        );
        assert_eq!(
            move_targets(two, 1, true),
            Some(("item-b".to_owned(), Some("item-a".to_owned())))
        );
        assert_eq!(move_targets(two, 1, false), None);
        assert_eq!(move_targets(two, 0, true), None);

        // Out-of-range indexes and missing item ids yield no move.
        assert_eq!(move_targets(&tracks, 4, true), None);
        assert_eq!(move_targets(&tracks, 4, false), None);
        assert_eq!(move_targets(&[], 0, true), None);
        assert_eq!(move_targets(&[], 0, false), None);

        let mut missing_moved = sample_tracks();
        missing_moved[2].playlist_item_id = None;
        assert_eq!(move_targets(&missing_moved, 2, true), None);
        assert_eq!(move_targets(&missing_moved, 2, false), None);

        let mut missing_up_anchor = sample_tracks();
        missing_up_anchor[2].playlist_item_id = None;
        assert_eq!(
            move_targets(&missing_up_anchor, 3, true),
            None,
            "moving D before C needs C's item id"
        );
        assert_eq!(
            move_targets(&missing_up_anchor, 2, true),
            None,
            "the moved track needs its own item id"
        );
        assert_eq!(
            move_targets(&missing_up_anchor, 1, true),
            Some(("item-b".to_owned(), Some("item-a".to_owned()))),
            "other moves are unaffected by a missing item id"
        );

        let mut missing_down_anchor = sample_tracks();
        missing_down_anchor[3].playlist_item_id = None;
        assert_eq!(
            move_targets(&missing_down_anchor, 1, false),
            None,
            "moving B down before D needs D's item id"
        );
        assert_eq!(
            move_targets(&missing_down_anchor, 2, false),
            Some(("item-c".to_owned(), None)),
            "moving C to the end needs no anchor item id"
        );
        assert_eq!(
            move_targets(&missing_down_anchor, 0, false),
            Some(("item-a".to_owned(), Some("item-c".to_owned())))
        );
    }

    #[test]
    fn playlists_list_renders_sections_kind_labels_placeholder_and_states() {
        let dir = tempfile::tempdir().unwrap();
        let (mut app, mut cmd_rx) = test_app(&dir);
        let ctx = egui::Context::default();
        let draw = |ui: &mut egui::Ui, app: &mut App| show(ui, app);
        loaded_library(&mut app);
        app.view = View::Playlists;
        app.library.playlists = vec![
            library_playlist("owned", "Owned List", "USER", Some(2)),
            library_playlist("saved", "Saved List", "USER", Some(3)),
            library_playlist("tidal", "Tidal List", "TIDAL", Some(4)),
        ];
        app.library.owned_ids = HashSet::from(["owned".to_owned(), "missing-owned".to_owned()]);

        let texts = run_texts(&ctx, &mut app, &draw);
        for expected in [
            "Playlists",
            "New playlist",
            "Owned",
            "Saved",
            "From Tidal",
            "Owned List",
            "Saved List",
            "Tidal List",
            "Untitled playlist",
        ] {
            assert!(has(&texts, expected), "missing {expected:?} in {texts:?}");
        }
        assert!(
            has_containing(&texts, "2 tracks · Owned"),
            "kind label must accompany the track count: {texts:?}"
        );
        let pos = |needle: &str| texts.iter().position(|t| t == needle).unwrap();
        assert!(pos("Owned") < pos("Owned List"));
        assert!(pos("Owned List") < pos("Saved"));
        assert!(pos("Saved") < pos("Saved List"));
        assert!(pos("Saved List") < pos("From Tidal"));
        assert!(pos("From Tidal") < pos("Tidal List"));
        assert!(
            requests_since(&mut cmd_rx).is_empty(),
            "loaded list must not re-request"
        );

        // Loaded empty state.
        app.library.playlists.clear();
        app.library.owned_ids.clear();
        let texts = run_texts(&ctx, &mut app, &draw);
        assert!(
            has(&texts, "You don't have any playlists yet."),
            "empty state missing: {texts:?}"
        );

        // Loading state.
        app.library.loaded[LibraryTab::Playlists.index()] = false;
        app.library.loading[LibraryTab::Playlists.index()] = true;
        let texts = run_texts(&ctx, &mut app, &draw);
        assert!(has(&texts, "Loading…"), "{texts:?}");
        assert!(!has(&texts, "You don't have any playlists yet."));

        // Error state with Retry re-issues both membership requests.
        app.library.loading[LibraryTab::Playlists.index()] = false;
        app.library.errors[LibraryTab::Playlists.index()] =
            Some(i18n::strings(app.lang).library_load_failed.to_owned());
        let texts = run_texts(&ctx, &mut app, &draw);
        assert!(has(&texts, "Could not load your library."), "{texts:?}");
        assert!(has(&texts, "Retry"), "{texts:?}");
        let output = click_label(&ctx, &mut app, "Retry", &draw);
        output.drop_without_applying_deltas();
        let reqs = requests_since(&mut cmd_rx);
        assert!(
            reqs.iter()
                .any(|(_, req)| matches!(req, ApiRequest::UserPlaylists)),
            "retry must request playlists: {reqs:?}"
        );
        assert!(
            reqs.iter()
                .any(|(_, req)| matches!(req, ApiRequest::OwnedPlaylistIds)),
            "retry must request owned ids: {reqs:?}"
        );
        assert!(app.library.loading[LibraryTab::Playlists.index()]);
        assert!(app.library.errors[LibraryTab::Playlists.index()].is_none());
    }

    #[test]
    fn playlists_new_button_and_dialog_create_and_cancel() {
        let dir = tempfile::tempdir().unwrap();
        let (mut app, mut cmd_rx) = test_app(&dir);
        let ctx = egui::Context::default();
        let list_draw = |ui: &mut egui::Ui, app: &mut App| show(ui, app);
        let dialogs_only = |_: &mut egui::Ui, _: &mut App| {};
        loaded_library(&mut app);
        app.view = View::Playlists;

        let output = click_label(&ctx, &mut app, "New playlist", &list_draw);
        output.drop_without_applying_deltas();
        assert!(
            app.playlist_dialogs.create_open,
            "New playlist opens the dialog"
        );
        assert!(requests_since(&mut cmd_rx).is_empty());

        // A newly created egui Area is invisible on its first frame: prime.
        run_frame(&ctx, screen_input(vec![]), &mut app, &dialogs_only)
            .drop_without_applying_deltas();
        let output = run_frame(&ctx, screen_input(vec![]), &mut app, &dialogs_only);
        let texts = rendered_texts(&output);
        output.drop_without_applying_deltas();
        for expected in ["New playlist", "Playlist name", "Create", "Cancel"] {
            assert!(has(&texts, expected), "missing {expected:?} in {texts:?}");
        }

        // Empty draft cannot be submitted; Cancel closes without requests.
        let output = click_label(&ctx, &mut app, "Cancel", &dialogs_only);
        output.drop_without_applying_deltas();
        assert!(!app.playlist_dialogs.create_open);
        assert!(requests_since(&mut cmd_rx).is_empty());

        app.open_create_playlist_dialog();
        app.playlist_dialogs.create_name = "Focus Mix".to_owned();
        run_frame(&ctx, screen_input(vec![]), &mut app, &dialogs_only)
            .drop_without_applying_deltas();
        let output = click_label(&ctx, &mut app, "Create", &dialogs_only);
        output.drop_without_applying_deltas();
        assert!(!app.playlist_dialogs.create_open);
        let reqs = requests_since(&mut cmd_rx);
        assert!(
            reqs.iter().any(
                |(_, req)| matches!(req, ApiRequest::CreatePlaylist { name } if name == "Focus Mix")
            ),
            "Create must dispatch CreatePlaylist: {reqs:?}"
        );
    }

    #[test]
    fn playlist_detail_renders_header_controls_owned_actions_and_states() {
        let dir = tempfile::tempdir().unwrap();
        let (mut app, mut cmd_rx) = test_app(&dir);
        let ctx = egui::Context::default();
        loaded_library(&mut app);
        app.library.playlists = vec![library_playlist("p1", "Road Trip", "USER", Some(2))];

        // Non-owned playlist: Save/Unsave offered, no per-track edit controls.
        app.playlist_detail = detail_state("p1", PlaylistKind::User);
        let draw = |ui: &mut egui::Ui, app: &mut App| {
            show_detail(
                ui,
                app,
                "p1".to_owned(),
                PlaylistKind::User,
                "Road Trip".to_owned(),
            );
        };
        let texts = run_texts(&ctx, &mut app, &draw);
        for expected in [
            "Road Trip",
            "Saved",
            "2 tracks",
            "Windows down",
            "Play",
            "Shuffle",
            "Save",
            "First Song",
            "Second Song",
            "2:05",
            "Load more",
        ] {
            assert!(has(&texts, expected), "missing {expected:?} in {texts:?}");
        }
        for hidden in ["↑", "↓", "✕"] {
            assert!(
                !has(&texts, hidden),
                "non-owned detail must not show {hidden:?}"
            );
        }

        // Save dispatches SetPlaylistSaved; Load more requests the stored next link.
        let output = click_label(&ctx, &mut app, "Save", &draw);
        output.drop_without_applying_deltas();
        let reqs = requests_since(&mut cmd_rx);
        assert!(reqs.iter().any(|(_, req)| matches!(
            req,
            ApiRequest::SetPlaylistSaved { uuid, saved: true } if uuid == "p1"
        )));
        let output = click_label(&ctx, &mut app, "Load more", &draw);
        output.drop_without_applying_deltas();
        let reqs = requests_since(&mut cmd_rx);
        let load_more_id = reqs
            .iter()
            .find_map(|(id, req)| match req {
                ApiRequest::PlaylistTracks {
                    uuid,
                    next: Some(next),
                } if uuid == "p1" && next == "/next-page" => Some(*id),
                _ => None,
            })
            .unwrap_or_else(|| panic!("Load more must request the stored next link: {reqs:?}"));
        assert!(app.playlist_detail.loading_more);
        // Settle the load-more request so the owned-state frame below is not
        // guarded by an in-flight page request.
        app.handle_api_event(crate::api::ApiEvent::Response {
            id: load_more_id,
            session_generation: 1,
            result: Err(crate::api::ApiError::Transport("offline".to_owned())),
        });
        assert!(!app.playlist_detail.loading_more);

        // Owned playlist: per-track ↑ ↓ ✕ controls are rendered and wired.
        let mut owned = detail_state("p1", PlaylistKind::Yours);
        owned.owned = true;
        owned.next = None;
        app.playlist_detail = owned;
        let draw_owned = |ui: &mut egui::Ui, app: &mut App| {
            show_detail(
                ui,
                app,
                "p1".to_owned(),
                PlaylistKind::Yours,
                "Road Trip".to_owned(),
            );
        };
        let texts = run_texts(&ctx, &mut app, &draw_owned);
        for expected in ["↑", "↓", "✕", "Owned"] {
            assert!(has(&texts, expected), "missing {expected:?} in {texts:?}");
        }
        assert!(!has(&texts, "Save"), "owned playlist must not offer Save");

        // Move down on the first row of two is second-to-last → before None
        // (positionBefore omitted = move to the end). The confirmed move marks
        // the snapshot stale and requires the authoritative refresh before the
        // next edit is allowed.
        let output = click_label(&ctx, &mut app, "↓", &draw_owned);
        output.drop_without_applying_deltas();
        let reqs = requests_since(&mut cmd_rx);
        let move_id = *reqs
            .iter()
            .find_map(|(id, req)| match req {
                ApiRequest::MovePlaylistItem {
                    uuid,
                    track_id: 1,
                    item_id,
                    before_item_id: None,
                } if uuid == "p1" && item_id == "item-1" => Some(id),
                _ => None,
            })
            .unwrap_or_else(|| panic!("expected boundary move request: {reqs:?}"));
        app.handle_api_event(crate::api::ApiEvent::Response {
            id: move_id,
            session_generation: 1,
            result: Ok(crate::api::ApiPayload::Unit),
        });
        assert!(app.playlist_tracks_is_stale("p1"));
        let reqs = requests_since(&mut cmd_rx);
        let refresh_id = *reqs
            .iter()
            .find_map(|(id, req)| match req {
                ApiRequest::PlaylistTracks { uuid, next: None } if uuid == "p1" => Some(id),
                _ => None,
            })
            .expect("authoritative refresh after move");
        app.handle_api_event(crate::api::ApiEvent::Response {
            id: refresh_id,
            session_generation: 1,
            result: Ok(crate::api::ApiPayload::PlaylistPage(
                crate::api::PlaylistPage {
                    tracks: vec![
                        detail_track(1, "First Song", Some("item-1")),
                        detail_track(2, "Second Song", Some("item-2")),
                    ],
                    total: 2,
                    next: None,
                    description: None,
                    cover: None,
                },
            )),
        });
        assert!(!app.playlist_tracks_is_stale("p1"));

        // Remove (first row ✕) requires item id and dispatches RemoveFromPlaylist.
        let output = click_label(&ctx, &mut app, "✕", &draw_owned);
        output.drop_without_applying_deltas();
        let reqs = requests_since(&mut cmd_rx);
        assert!(reqs.iter().any(|(_, req)| matches!(
            req,
            ApiRequest::RemoveFromPlaylist { uuid, track_id: 1, item_id } if uuid == "p1" && item_id == "item-1"
        )));

        // Header overflow menu exposes add-all-to-queue, copy link and owned editing.
        let output = click_label(&ctx, &mut app, "⋯", &draw_owned);
        output.drop_without_applying_deltas();
        let output = run_frame(&ctx, screen_input(vec![]), &mut app, &draw_owned);
        let texts = rendered_texts(&output);
        output.drop_without_applying_deltas();
        for expected in ["Add all to queue", "Copy Tidal link", "Rename", "Delete"] {
            assert!(
                has(&texts, expected),
                "missing overflow item {expected:?} in {texts:?}"
            );
        }

        // Loading, error + Retry and empty states.
        app.playlist_detail = PlaylistDetailState {
            uuid: "p1".to_owned(),
            kind: Some(PlaylistKind::User),
            title: "Road Trip".to_owned(),
            loading: true,
            ..PlaylistDetailState::default()
        };
        let draw_user = |ui: &mut egui::Ui, app: &mut App| {
            show_detail(
                ui,
                app,
                "p1".to_owned(),
                PlaylistKind::User,
                "Road Trip".to_owned(),
            );
        };
        let texts = run_texts(&ctx, &mut app, &draw_user);
        assert!(has(&texts, "Loading…"), "{texts:?}");
        assert!(!has(&texts, "First Song"));

        app.playlist_detail = PlaylistDetailState {
            uuid: "p1".to_owned(),
            kind: Some(PlaylistKind::User),
            title: "Road Trip".to_owned(),
            loading: false,
            error: Some(i18n::strings(app.lang).playlist_load_failed.to_owned()),
            ..PlaylistDetailState::default()
        };
        let _ = requests_since(&mut cmd_rx);
        let texts = run_texts(&ctx, &mut app, &draw_user);
        assert!(has(&texts, "Could not load the playlist."), "{texts:?}");
        assert!(has(&texts, "Retry"), "{texts:?}");
        let output = click_label(&ctx, &mut app, "Retry", &draw_user);
        output.drop_without_applying_deltas();
        assert!(app.playlist_detail.loading);
        assert!(app.playlist_detail.error.is_none());
        let reqs = requests_since(&mut cmd_rx);
        assert!(
            reqs.iter()
                .any(|(_, req)| matches!(req, ApiRequest::Playlist { uuid } if uuid == "p1"))
        );
        assert!(reqs.iter().any(|(_, req)| matches!(req, ApiRequest::PlaylistTracks { uuid, next: None } if uuid == "p1")));

        app.playlist_detail = PlaylistDetailState {
            uuid: "p1".to_owned(),
            kind: Some(PlaylistKind::User),
            title: "Road Trip".to_owned(),
            loading: false,
            error: None,
            ..PlaylistDetailState::default()
        };
        let texts = run_texts(&ctx, &mut app, &draw_user);
        assert!(has(&texts, "This playlist has no tracks."), "{texts:?}");
    }

    #[test]
    fn playlist_mix_detail_hides_editing_controls_and_shows_page_meta() {
        let dir = tempfile::tempdir().unwrap();
        let (mut app, mut cmd_rx) = test_app(&dir);
        let ctx = egui::Context::default();
        loaded_library(&mut app);
        let mut state = detail_state("mix-1", PlaylistKind::Mix);
        state.title = "Daily Mix 1".to_owned();
        state.description = Some("Made for you".to_owned());
        state.next = None;
        state.cover = Some("cover-mix".to_owned());
        app.playlist_detail = state;
        let draw = |ui: &mut egui::Ui, app: &mut App| {
            show_detail(
                ui,
                app,
                "mix-1".to_owned(),
                PlaylistKind::Mix,
                "Daily Mix 1".to_owned(),
            );
        };
        let texts = run_texts(&ctx, &mut app, &draw);
        for expected in [
            "Daily Mix 1",
            "Mix",
            "2 tracks",
            "Made for you",
            "Play",
            "Shuffle",
            "First Song",
            "Second Song",
        ] {
            assert!(has(&texts, expected), "missing {expected:?} in {texts:?}");
        }
        for hidden in ["Save", "Unsave", "↑", "↓", "✕", "Load more"] {
            assert!(
                !has(&texts, hidden),
                "Mix detail must not show {hidden:?}: {texts:?}"
            );
        }
        let output = click_label(&ctx, &mut app, "⋯", &draw);
        output.drop_without_applying_deltas();
        let output = run_frame(&ctx, screen_input(vec![]), &mut app, &draw);
        let texts = rendered_texts(&output);
        output.drop_without_applying_deltas();
        assert!(has(&texts, "Add all to queue"), "{texts:?}");
        for hidden in ["Rename", "Delete", "Copy Tidal link"] {
            assert!(
                !has(&texts, hidden),
                "Mix menu must not offer {hidden:?}: {texts:?}"
            );
        }
        assert!(
            requests_since(&mut cmd_rx).is_empty(),
            "rendering an already-loaded Mix must not issue requests"
        );
    }

    #[test]
    fn playlist_dialogs_rename_delete_validate_cancel_and_escape() {
        let dir = tempfile::tempdir().unwrap();
        let (mut app, mut cmd_rx) = test_app(&dir);
        let ctx = egui::Context::default();
        let dialogs_only = |_: &mut egui::Ui, _: &mut App| {};
        loaded_library(&mut app);
        app.library.owned_ids = HashSet::from(["p1".to_owned()]);

        // Rename dialog shows the draft and dispatches the trimmed name.
        app.open_rename_playlist_dialog("p1", "Old Name");
        // A newly created egui Area is invisible on its first frame: prime.
        run_frame(&ctx, screen_input(vec![]), &mut app, &dialogs_only)
            .drop_without_applying_deltas();
        let output = run_frame(&ctx, screen_input(vec![]), &mut app, &dialogs_only);
        let texts = rendered_texts(&output);
        output.drop_without_applying_deltas();
        for expected in ["Rename playlist", "Old Name", "Rename", "Cancel"] {
            assert!(has(&texts, expected), "missing {expected:?} in {texts:?}");
        }
        app.playlist_dialogs.rename.as_mut().unwrap().name = "  New Name  ".to_owned();
        let output = click_label(&ctx, &mut app, "Rename", &dialogs_only);
        output.drop_without_applying_deltas();
        assert!(app.playlist_dialogs.rename.is_none());
        let reqs = requests_since(&mut cmd_rx);
        assert!(reqs.iter().any(|(_, req)| matches!(
            req,
            ApiRequest::RenamePlaylist { uuid, name } if uuid == "p1" && name == "New Name"
        )));

        // Delete confirmation: Cancel closes without mutation.
        app.open_delete_playlist_dialog("p1", "Old Name");
        run_frame(&ctx, screen_input(vec![]), &mut app, &dialogs_only)
            .drop_without_applying_deltas();
        let output = run_frame(&ctx, screen_input(vec![]), &mut app, &dialogs_only);
        let texts = rendered_texts(&output);
        output.drop_without_applying_deltas();
        for expected in [
            "Delete playlist",
            "Delete playlist “Old Name”? This can’t be undone.",
            "Delete",
            "Cancel",
        ] {
            assert!(has(&texts, expected), "missing {expected:?} in {texts:?}");
        }
        let output = click_label(&ctx, &mut app, "Cancel", &dialogs_only);
        output.drop_without_applying_deltas();
        assert!(app.playlist_dialogs.delete.is_none());
        assert!(requests_since(&mut cmd_rx).is_empty());

        // Confirming Delete dispatches DeletePlaylist and closes the dialog.
        app.open_delete_playlist_dialog("p1", "Old Name");
        run_frame(&ctx, screen_input(vec![]), &mut app, &dialogs_only)
            .drop_without_applying_deltas();
        let output = click_label(&ctx, &mut app, "Delete", &dialogs_only);
        output.drop_without_applying_deltas();
        assert!(app.playlist_dialogs.delete.is_none());
        let reqs = requests_since(&mut cmd_rx);
        assert!(reqs.iter().any(|(_, req)| matches!(
            req,
            ApiRequest::DeletePlaylist { uuid } if uuid == "p1"
        )));

        // Escape closes the create dialog without dispatching anything.
        app.open_create_playlist_dialog();
        run_frame(&ctx, screen_input(vec![]), &mut app, &dialogs_only)
            .drop_without_applying_deltas();
        let esc = screen_input(vec![Event::Key {
            key: Key::Escape,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: Modifiers::default(),
        }]);
        run_frame(&ctx, esc, &mut app, &dialogs_only).drop_without_applying_deltas();
        assert!(!app.playlist_dialogs.create_open);
        assert!(requests_since(&mut cmd_rx).is_empty());
    }

    #[test]
    fn playlist_detail_disables_down_move_at_loaded_page_boundary_while_more_pages_remain() {
        let dir = tempfile::tempdir().unwrap();
        let (mut app, mut cmd_rx) = test_app(&dir);
        let ctx = egui::Context::default();
        loaded_library(&mut app);

        // Two loaded tracks with a next page: Down on the first track is
        // second-to-last and would need an unseen anchor → disabled.
        let mut boundary = detail_state("p1", PlaylistKind::Yours);
        boundary.owned = true;
        boundary.next = Some("/next".to_owned());
        app.playlist_detail = boundary;
        let draw = |ui: &mut egui::Ui, app: &mut App| {
            show_detail(
                ui,
                app,
                "p1".to_owned(),
                PlaylistKind::Yours,
                "Road Trip".to_owned(),
            );
        };
        let output = click_label(&ctx, &mut app, "↓", &draw);
        output.drop_without_applying_deltas();
        assert!(
            requests_since(&mut cmd_rx).is_empty(),
            "boundary Down must be disabled while a next page remains"
        );

        // With three loaded tracks and next Some, row 0's anchor (index 2) is
        // loaded, so its Down still dispatches with the real anchor.
        let mut three = detail_state("p1", PlaylistKind::Yours);
        three.owned = true;
        three.next = Some("/next".to_owned());
        three.total = 4;
        three.tracks = vec![
            detail_track(1, "First Song", Some("item-1")),
            detail_track(2, "Second Song", Some("item-2")),
            detail_track(3, "Third Song", Some("item-3")),
        ];
        app.playlist_detail = three;
        let output = click_label(&ctx, &mut app, "↓", &draw);
        output.drop_without_applying_deltas();
        let reqs = requests_since(&mut cmd_rx);
        assert!(
            reqs.iter().any(|(_, req)| matches!(
                req,
                ApiRequest::MovePlaylistItem {
                    uuid,
                    track_id: 1,
                    item_id,
                    before_item_id: Some(before)
                } if uuid == "p1" && item_id == "item-1" && before == "item-3"
            )),
            "non-boundary Down must still work: {reqs:?}"
        );

        // Confirmed complete list (next None): the two-track boundary Down is
        // enabled and targets the end (before_item_id = None).
        let dir2 = tempfile::tempdir().unwrap();
        let (mut app2, mut cmd_rx2) = test_app(&dir2);
        let ctx2 = egui::Context::default();
        loaded_library(&mut app2);
        let mut complete = detail_state("p1", PlaylistKind::Yours);
        complete.owned = true;
        complete.next = None;
        app2.playlist_detail = complete;
        let draw2 = |ui: &mut egui::Ui, app: &mut App| {
            show_detail(
                ui,
                app,
                "p1".to_owned(),
                PlaylistKind::Yours,
                "Road Trip".to_owned(),
            );
        };
        let output = click_label(&ctx2, &mut app2, "↓", &draw2);
        output.drop_without_applying_deltas();
        let reqs = requests_since(&mut cmd_rx2);
        assert!(
            reqs.iter().any(|(_, req)| matches!(
                req,
                ApiRequest::MovePlaylistItem {
                    uuid,
                    track_id: 1,
                    item_id,
                    before_item_id: None
                } if uuid == "p1" && item_id == "item-1"
            )),
            "complete-list boundary Down must target the end: {reqs:?}"
        );
    }

    #[test]
    fn playlist_detail_add_all_to_queue_auto_loads_remaining_pages() {
        let dir = tempfile::tempdir().unwrap();
        let (mut app, mut cmd_rx) = test_app(&dir);
        let ctx = egui::Context::default();
        loaded_library(&mut app);

        let mut paginated = detail_state("p1", PlaylistKind::Yours);
        paginated.owned = true;
        paginated.next = Some("/next".to_owned());
        paginated.total = 3;
        app.playlist_detail = paginated;
        let draw = |ui: &mut egui::Ui, app: &mut App| {
            show_detail(
                ui,
                app,
                "p1".to_owned(),
                PlaylistKind::Yours,
                "Road Trip".to_owned(),
            );
        };

        // With a continuation page pending, Add all to queue starts loading
        // the remaining pages instead of doing nothing.
        let output = click_label(&ctx, &mut app, "⋯", &draw);
        output.drop_without_applying_deltas();
        run_frame(&ctx, screen_input(vec![]), &mut app, &draw).drop_without_applying_deltas();
        let output = click_label(&ctx, &mut app, "Add all to queue", &draw);
        output.drop_without_applying_deltas();
        let reqs = requests_since(&mut cmd_rx);
        let next_id = reqs
            .iter()
            .find_map(|(id, req)| match req {
                ApiRequest::PlaylistTracks {
                    uuid,
                    next: Some(next),
                } if uuid == "p1" && next == "/next" => Some(*id),
                _ => None,
            })
            .unwrap_or_else(|| panic!("Add all to queue must load the next page: {reqs:?}"));
        assert_eq!(
            app.queue.len(),
            0,
            "nothing is queued until every page is loaded"
        );
        assert!(
            app.toasts.items.is_empty(),
            "the success toast waits for the complete queue action"
        );

        // The final page completes the list; the deferred action enqueues all
        // tracks and toasts exactly once.
        app.handle_api_event(page_event(
            next_id,
            vec![detail_track(3, "Third Song", Some("item-3"))],
            3,
            None,
        ));
        assert_eq!(
            app.queue
                .playback_order()
                .iter()
                .map(|t| t.id)
                .collect::<Vec<_>>(),
            vec![1, 2, 3]
        );
        let toast_text = i18n::strings(app.lang).toast_added_to_queue;
        assert_eq!(
            app.toasts
                .items
                .iter()
                .filter(|t| t.text == toast_text)
                .count(),
            1,
            "Add all to queue must toast once for the complete playlist"
        );

        // A complete, fresh playlist still enqueues immediately in one click.
        let dir2 = tempfile::tempdir().unwrap();
        let (mut app2, _cmd_rx2) = test_app(&dir2);
        let ctx2 = egui::Context::default();
        loaded_library(&mut app2);
        let mut complete = detail_state("p1", PlaylistKind::Yours);
        complete.owned = true;
        complete.next = None;
        complete.total = 3;
        complete
            .tracks
            .push(detail_track(3, "Third Song", Some("item-3")));
        app2.playlist_detail = complete;
        let output = click_label(&ctx2, &mut app2, "⋯", &draw);
        output.drop_without_applying_deltas();
        run_frame(&ctx2, screen_input(vec![]), &mut app2, &draw).drop_without_applying_deltas();
        let output = click_label(&ctx2, &mut app2, "Add all to queue", &draw);
        output.drop_without_applying_deltas();
        assert_eq!(app2.queue.len(), 3);
    }

    #[test]
    fn playlist_detail_playback_and_queue_require_complete_fresh_tracks() {
        let three_tracks = vec![
            detail_track(1, "First Song", Some("item-1")),
            detail_track(2, "Second Song", Some("item-2")),
            detail_track(3, "Third Song", Some("item-3")),
        ];
        let draw = |ui: &mut egui::Ui, app: &mut App| {
            show_detail(
                ui,
                app,
                "p1".to_owned(),
                PlaylistKind::Yours,
                "Road Trip".to_owned(),
            );
        };

        // Partial pagination: Play starts draining the missing page, and no
        // action queues partial tracks before the list is complete.
        let dir = tempfile::tempdir().unwrap();
        let (mut app, mut cmd_rx) = test_app(&dir);
        let ctx = egui::Context::default();
        loaded_library(&mut app);
        let mut partial = detail_state("p1", PlaylistKind::Yours);
        partial.owned = true;
        partial.next = Some("/next".to_owned());
        partial.total = 4;
        partial.tracks = three_tracks.clone();
        app.playlist_detail = partial;
        let output = click_label(&ctx, &mut app, "Play", &draw);
        output.drop_without_applying_deltas();
        let reqs = requests_since(&mut cmd_rx);
        let next_id = reqs
            .iter()
            .find_map(|(id, req)| match req {
                ApiRequest::PlaylistTracks {
                    uuid,
                    next: Some(next),
                } if uuid == "p1" && next == "/next" => Some(*id),
                _ => None,
            })
            .unwrap_or_else(|| panic!("Play must start loading the next page: {reqs:?}"));
        assert_eq!(
            app.queue.len(),
            0,
            "Play must wait for the complete playlist before starting"
        );
        assert!(
            !reqs
                .iter()
                .any(|(_, req)| matches!(req, ApiRequest::ResolveStream { .. })),
            "a partial playlist must not resolve streams: {reqs:?}"
        );
        // Extra clicks while the playlist is draining are ignored.
        let output = click_label(&ctx, &mut app, "Shuffle", &draw);
        output.drop_without_applying_deltas();
        let output = row_double_click(&ctx, &mut app, 1, &draw);
        output.drop_without_applying_deltas();
        let output = click_label(&ctx, &mut app, "⋯", &draw);
        output.drop_without_applying_deltas();
        run_frame(&ctx, screen_input(vec![]), &mut app, &draw).drop_without_applying_deltas();
        let output = click_label(&ctx, &mut app, "Add all to queue", &draw);
        output.drop_without_applying_deltas();
        assert_eq!(app.queue.len(), 0);
        assert!(
            requests_since(&mut cmd_rx).is_empty(),
            "clicks while draining must not start extra work"
        );
        // Completing the last page starts full in-order playback from track 1.
        app.handle_api_event(page_event(
            next_id,
            vec![detail_track(4, "Fourth Song", Some("item-4"))],
            4,
            None,
        ));
        assert_eq!(
            app.queue
                .playback_order()
                .iter()
                .map(|t| t.id)
                .collect::<Vec<_>>(),
            vec![1, 2, 3, 4],
            "draining Play must queue every page in order"
        );
        assert_eq!(app.queue.current().map(|t| t.id), Some(1));
        let reqs = requests_since(&mut cmd_rx);
        assert!(
            reqs.iter()
                .any(|(_, req)| matches!(req, ApiRequest::ResolveStream { track_id: 1, .. })),
            "draining Play must resolve the first track: {reqs:?}"
        );

        // Complete playlist: Play queues all tracks in order and starts track 1.
        let dir_play = tempfile::tempdir().unwrap();
        let (mut app_play, mut rx_play) = test_app(&dir_play);
        let ctx_play = egui::Context::default();
        loaded_library(&mut app_play);
        let mut complete = detail_state("p1", PlaylistKind::Yours);
        complete.owned = true;
        complete.next = None;
        complete.total = 3;
        complete.tracks = three_tracks.clone();
        app_play.playlist_detail = complete.clone();
        let output = click_label(&ctx_play, &mut app_play, "Play", &draw);
        output.drop_without_applying_deltas();
        assert_eq!(
            app_play
                .queue
                .playback_order()
                .iter()
                .map(|t| t.id)
                .collect::<Vec<_>>(),
            vec![1, 2, 3],
            "Play on a complete playlist must queue every track in order"
        );
        let reqs = requests_since(&mut rx_play);
        assert!(
            reqs.iter()
                .any(|(_, req)| matches!(req, ApiRequest::ResolveStream { track_id: 1, .. })),
            "Play must start resolving the first track: {reqs:?}"
        );

        // Complete playlist: Shuffle includes every track.
        let dir_shuffle = tempfile::tempdir().unwrap();
        let (mut app_shuffle, _rx_shuffle) = test_app(&dir_shuffle);
        let ctx_shuffle = egui::Context::default();
        loaded_library(&mut app_shuffle);
        app_shuffle.playlist_detail = complete.clone();
        let output = click_label(&ctx_shuffle, &mut app_shuffle, "Shuffle", &draw);
        output.drop_without_applying_deltas();
        let mut shuffled = app_shuffle
            .queue
            .playback_order()
            .iter()
            .map(|t| t.id)
            .collect::<Vec<_>>();
        shuffled.sort();
        assert_eq!(shuffled, vec![1, 2, 3]);
        assert_eq!(app_shuffle.queue.len(), 3);

        // Complete playlist: double-clicking a row starts the whole playlist at
        // that row index.
        let dir_row = tempfile::tempdir().unwrap();
        let (mut app_row, mut rx_row) = test_app(&dir_row);
        let ctx_row = egui::Context::default();
        loaded_library(&mut app_row);
        app_row.playlist_detail = complete.clone();
        let output = row_double_click(&ctx_row, &mut app_row, 2, &draw);
        output.drop_without_applying_deltas();
        assert_eq!(
            app_row.queue.current().map(|t| t.id),
            Some(2),
            "double-click must start playback from the activated row"
        );
        assert_eq!(app_row.queue.len(), 3);
        let reqs = requests_since(&mut rx_row);
        assert!(
            reqs.iter()
                .any(|(_, req)| matches!(req, ApiRequest::ResolveStream { track_id: 2, .. })),
            "row activation must resolve the clicked track: {reqs:?}"
        );

        // Stale post-edit snapshot (refresh pending/failed): blocked until the
        // authoritative refresh clears the stale flag.
        let dir_stale = tempfile::tempdir().unwrap();
        let (mut app_stale, mut rx_stale) = test_app(&dir_stale);
        let ctx_stale = egui::Context::default();
        loaded_library(&mut app_stale);
        app_stale.playlist_detail = complete.clone();
        app_stale.mark_playlist_tracks_stale("p1");
        let output = click_label(&ctx_stale, &mut app_stale, "Play", &draw);
        output.drop_without_applying_deltas();
        assert_eq!(app_stale.queue.len(), 0, "stale snapshot must not play");
        let output = click_label(&ctx_stale, &mut app_stale, "Shuffle", &draw);
        output.drop_without_applying_deltas();
        assert_eq!(app_stale.queue.len(), 0, "stale snapshot must not shuffle");
        let output = row_double_click(&ctx_stale, &mut app_stale, 1, &draw);
        output.drop_without_applying_deltas();
        assert_eq!(
            app_stale.queue.len(),
            0,
            "stale snapshot must not start from a row"
        );
        let output = click_label(&ctx_stale, &mut app_stale, "⋯", &draw);
        output.drop_without_applying_deltas();
        run_frame(&ctx_stale, screen_input(vec![]), &mut app_stale, &draw)
            .drop_without_applying_deltas();
        let output = click_label(&ctx_stale, &mut app_stale, "Add all to queue", &draw);
        output.drop_without_applying_deltas();
        assert_eq!(
            app_stale.queue.len(),
            0,
            "stale snapshot must not be added to the queue"
        );
        assert!(
            app_stale.toasts.items.is_empty(),
            "blocked stale queue action must not report success"
        );
        assert!(
            requests_since(&mut rx_stale).is_empty(),
            "blocked stale playback/queue must not request streams"
        );

        // Clearing stale (authoritative refresh succeeded) re-enables Play.
        app_stale.clear_playlist_tracks_stale("p1");
        let output = click_label(&ctx_stale, &mut app_stale, "Play", &draw);
        output.drop_without_applying_deltas();
        assert_eq!(
            app_stale.queue.len(),
            3,
            "fresh complete playlist plays normally again"
        );
    }

    #[test]
    fn playlist_detail_download_button_respects_pagination_and_enqueues_tracks() {
        use crate::downloads::worker::DownloadCmd;

        let dir = tempfile::tempdir().unwrap();
        let (mut app, mut cmd_rx) = test_app(&dir);
        let (dl_tx, mut dl_rx) = tokio::sync::mpsc::unbounded_channel();
        app.downloads.handle = Some(crate::downloads::worker::DownloadHandle::new(dl_tx));
        let ctx = egui::Context::default();
        let draw = |ui: &mut egui::Ui, app: &mut App| {
            show_detail(
                ui,
                app,
                "p1".to_owned(),
                PlaylistKind::User,
                "Road Trip".to_owned(),
            );
        };

        // Incomplete pagination (a next page is still pending): Download starts
        // loading the remaining page and never enqueues a partial playlist.
        let mut state = detail_state("p1", PlaylistKind::User);
        state.total = 3;
        assert!(state.next.is_some());
        app.playlist_detail = state.clone();
        let texts = run_texts(&ctx, &mut app, &draw);
        assert!(has(&texts, "Download"), "{texts:?}");
        let output = click_label(&ctx, &mut app, "Download", &draw);
        output.drop_without_applying_deltas();
        let reqs = requests_since(&mut cmd_rx);
        let next_id = reqs
            .iter()
            .find_map(|(id, req)| match req {
                ApiRequest::PlaylistTracks {
                    uuid,
                    next: Some(next),
                } if uuid == "p1" && next == "/next-page" => Some(*id),
                _ => None,
            })
            .unwrap_or_else(|| panic!("Download must load the remaining page first: {reqs:?}"));
        assert!(
            dl_rx.try_recv().is_err(),
            "incomplete playlist must not be enqueued"
        );

        // The final page completes the list and triggers the deferred download
        // with every track in order.
        app.handle_api_event(page_event(
            next_id,
            vec![detail_track(3, "Third Song", Some("item-3"))],
            3,
            None,
        ));
        match dl_rx.try_recv().expect("playlist EnqueueTracks command") {
            DownloadCmd::EnqueueTracks { tracks, album_id } => {
                assert_eq!(
                    tracks.iter().map(|t| t.id).collect::<Vec<_>>(),
                    vec![1, 2, 3]
                );
                assert_eq!(album_id, None);
            }
            other => panic!("expected EnqueueTracks, got {other:?}"),
        }

        // Complete, fresh detail: Download enqueues every loaded track at once.
        state.next = None;
        state.loading_more = false;
        state.total = 2;
        app.playlist_detail = state;
        let output = click_label(&ctx, &mut app, "Download", &draw);
        output.drop_without_applying_deltas();
        match dl_rx.try_recv().expect("playlist EnqueueTracks command") {
            DownloadCmd::EnqueueTracks { tracks, album_id } => {
                assert_eq!(tracks.iter().map(|t| t.id).collect::<Vec<_>>(), vec![1, 2]);
                assert_eq!(album_id, None);
            }
            other => panic!("expected EnqueueTracks, got {other:?}"),
        }
    }

    fn page_event(
        id: u64,
        tracks: Vec<Track>,
        total: u32,
        next: Option<&str>,
    ) -> crate::api::ApiEvent {
        crate::api::ApiEvent::Response {
            id,
            session_generation: 1,
            result: Ok(crate::api::ApiPayload::PlaylistPage(
                crate::api::PlaylistPage {
                    tracks,
                    total,
                    next: next.map(str::to_owned),
                    description: None,
                    cover: None,
                },
            )),
        }
    }

    #[test]
    fn playlist_partial_play_auto_loads_remaining_pages_then_starts_in_order() {
        let dir = tempfile::tempdir().unwrap();
        let (mut app, mut cmd_rx) = test_app(&dir);
        let ctx = egui::Context::default();
        loaded_library(&mut app);
        let draw = |ui: &mut egui::Ui, app: &mut App| {
            show_detail(
                ui,
                app,
                "p1".to_owned(),
                PlaylistKind::Yours,
                "Road Trip".to_owned(),
            );
        };
        let mut partial = detail_state("p1", PlaylistKind::Yours);
        partial.owned = true;
        partial.total = 4;
        app.playlist_detail = partial;

        // Play stays actionable when more pages exist: the click starts loading
        // the remaining pages instead of silently doing nothing.
        let output = click_label(&ctx, &mut app, "Play", &draw);
        output.drop_without_applying_deltas();
        let reqs = requests_since(&mut cmd_rx);
        let first_next_id = reqs
            .iter()
            .find_map(|(id, req)| match req {
                ApiRequest::PlaylistTracks {
                    uuid,
                    next: Some(next),
                } if uuid == "p1" && next == "/next-page" => Some(*id),
                _ => None,
            })
            .unwrap_or_else(|| {
                panic!("Play on a partial playlist must request the next page: {reqs:?}")
            });
        assert_eq!(
            app.queue.len(),
            0,
            "nothing plays until every page has been loaded"
        );
        assert!(
            app.playlist_detail.loading_more,
            "the page request must be visible as in-flight"
        );

        // A continuation page that still has a next link keeps draining
        // automatically, without another click.
        app.handle_api_event(page_event(
            first_next_id,
            vec![detail_track(3, "Third Song", Some("item-3"))],
            4,
            Some("/page-3"),
        ));
        let reqs = requests_since(&mut cmd_rx);
        let second_next_id = reqs
            .iter()
            .find_map(|(id, req)| match req {
                ApiRequest::PlaylistTracks {
                    uuid,
                    next: Some(next),
                } if uuid == "p1" && next == "/page-3" => Some(*id),
                _ => None,
            })
            .unwrap_or_else(|| panic!("draining must continue automatically: {reqs:?}"));
        assert_eq!(app.queue.len(), 0);

        // The final page completes the playlist and immediately starts full
        // in-order playback from the first track.
        app.handle_api_event(page_event(
            second_next_id,
            vec![detail_track(4, "Fourth Song", Some("item-4"))],
            4,
            None,
        ));
        assert_eq!(
            app.queue
                .playback_order()
                .iter()
                .map(|track| track.id)
                .collect::<Vec<_>>(),
            vec![1, 2, 3, 4],
            "every page must be queued once draining completes"
        );
        assert_eq!(app.queue.current().map(|track| track.id), Some(1));
        let reqs = requests_since(&mut cmd_rx);
        assert!(
            reqs.iter()
                .any(|(_, req)| matches!(req, ApiRequest::ResolveStream { track_id: 1, .. })),
            "the first track must start resolving once complete: {reqs:?}"
        );
    }

    #[test]
    fn mix_with_next_page_shows_load_more_and_plays_after_loading() {
        let dir = tempfile::tempdir().unwrap();
        let (mut app, mut cmd_rx) = test_app(&dir);
        let ctx = egui::Context::default();
        loaded_library(&mut app);
        let draw = |ui: &mut egui::Ui, app: &mut App| {
            show_detail(
                ui,
                app,
                "m1".to_owned(),
                PlaylistKind::Mix,
                "Daily Mix".to_owned(),
            );
        };
        let mut mix = detail_state("m1", PlaylistKind::Mix);
        mix.total = 3;
        app.playlist_detail = mix;

        let texts = run_texts(&ctx, &mut app, &draw);
        assert!(
            has(&texts, "Load more"),
            "mixes with a continuation link must offer Load more: {texts:?}"
        );
        let output = click_label(&ctx, &mut app, "Load more", &draw);
        output.drop_without_applying_deltas();
        let reqs = requests_since(&mut cmd_rx);
        let next_id = reqs
            .iter()
            .find_map(|(id, req)| match req {
                ApiRequest::PlaylistTracks {
                    uuid,
                    next: Some(next),
                } if uuid == "m1" && next == "/next-page" => Some(*id),
                _ => None,
            })
            .unwrap_or_else(|| {
                panic!("Mix load more must request the continuation page: {reqs:?}")
            });
        app.handle_api_event(page_event(
            next_id,
            vec![detail_track(3, "Third Song", Some("item-3"))],
            3,
            None,
        ));
        assert_eq!(app.playlist_detail.tracks.len(), 3);
        assert!(!app.playlist_detail.loading_more);

        let output = click_label(&ctx, &mut app, "Play", &draw);
        output.drop_without_applying_deltas();
        assert_eq!(
            app.queue
                .playback_order()
                .iter()
                .map(|track| track.id)
                .collect::<Vec<_>>(),
            vec![1, 2, 3]
        );
        let reqs = requests_since(&mut cmd_rx);
        assert!(
            reqs.iter()
                .any(|(_, req)| matches!(req, ApiRequest::ResolveStream { track_id: 1, .. }))
        );
    }

    #[test]
    fn playlist_drain_failure_and_repeated_next_cancel_the_deferred_action() {
        let dir = tempfile::tempdir().unwrap();
        let (mut app, mut cmd_rx) = test_app(&dir);
        let ctx = egui::Context::default();
        loaded_library(&mut app);
        let draw = |ui: &mut egui::Ui, app: &mut App| {
            show_detail(
                ui,
                app,
                "p1".to_owned(),
                PlaylistKind::Yours,
                "Road Trip".to_owned(),
            );
        };
        app.playlist_detail = detail_state("p1", PlaylistKind::Yours);

        // A failed continuation page cancels the deferred Play and surfaces the
        // retryable error instead of leaving a stuck spinner.
        let output = click_label(&ctx, &mut app, "Play", &draw);
        output.drop_without_applying_deltas();
        let reqs = requests_since(&mut cmd_rx);
        let next_id = reqs
            .iter()
            .find_map(|(id, req)| match req {
                ApiRequest::PlaylistTracks {
                    uuid,
                    next: Some(_),
                } if uuid == "p1" => Some(*id),
                _ => None,
            })
            .expect("Play must request the next page");
        app.handle_api_event(crate::api::ApiEvent::Response {
            id: next_id,
            session_generation: 1,
            result: Err(crate::api::ApiError::Transport("offline".to_owned())),
        });
        assert!(!app.playlist_drain_in_progress("p1"));
        assert!(!app.playlist_detail.loading_more);
        assert_eq!(app.queue.len(), 0);
        assert!(app.playlist_detail.error.is_some());
        assert!(
            app.playlist_detail.next.is_some(),
            "the pending link stays available for Retry/Load more"
        );

        // A server repeating the exact link just requested must not make the
        // auto-drain loop: pagination stops, the action is cancelled and the
        // error is shown.
        app.playlist_detail = detail_state("p1", PlaylistKind::Yours);
        let output = click_label(&ctx, &mut app, "Play", &draw);
        output.drop_without_applying_deltas();
        let reqs = requests_since(&mut cmd_rx);
        let next_id = reqs
            .iter()
            .find_map(|(id, req)| match req {
                ApiRequest::PlaylistTracks {
                    uuid,
                    next: Some(_),
                } if uuid == "p1" => Some(*id),
                _ => None,
            })
            .expect("Play must request the next page");
        app.handle_api_event(page_event(
            next_id,
            vec![detail_track(3, "Third Song", Some("item-3"))],
            4,
            Some("/next-page"),
        ));
        assert!(!app.playlist_drain_in_progress("p1"));
        assert_eq!(app.queue.len(), 0);
        assert!(app.playlist_detail.next.is_none());
        assert!(app.playlist_detail.error.is_some());
        assert!(app.playlist_detail.pagination_incomplete);
        assert!(app.playlist_tracks_is_stale("p1"));
        assert!(
            requests_since(&mut cmd_rx).is_empty(),
            "the repeated cursor must not be requested again"
        );

        // Whole-playlist actions remain blocked after the cycle failure: Play
        // must neither dispatch nor consume the partial list.
        let output = click_label(&ctx, &mut app, "Play", &draw);
        output.drop_without_applying_deltas();
        assert_eq!(app.queue.len(), 0);
        assert!(requests_since(&mut cmd_rx).is_empty());

        // A fresh reload clears the incomplete-pagination block.
        app.open_playlist("p1".to_owned(), PlaylistKind::Yours, "Road Trip".to_owned());
        let reqs = requests_since(&mut cmd_rx);
        let reload_id = reqs
            .iter()
            .find_map(|(id, req)| match req {
                ApiRequest::PlaylistTracks { uuid, next: None } if uuid == "p1" => Some(*id),
                _ => None,
            })
            .expect("reload must request the first page again");
        app.handle_api_event(page_event(
            reload_id,
            vec![
                detail_track(1, "First Song", Some("item-1")),
                detail_track(2, "Second Song", Some("item-2")),
            ],
            2,
            None,
        ));
        assert!(!app.playlist_detail.pagination_incomplete);
        assert!(!app.playlist_tracks_is_stale("p1"));
        let output = click_label(&ctx, &mut app, "Play", &draw);
        output.drop_without_applying_deltas();
        assert_eq!(app.queue.len(), 2);
    }

    #[test]
    fn playlist_multi_page_cursor_cycle_blocks_actions_and_moves_until_reload() {
        let dir = tempfile::tempdir().unwrap();
        let (mut app, mut cmd_rx) = test_app(&dir);
        let ctx = egui::Context::default();
        loaded_library(&mut app);
        let draw = |ui: &mut egui::Ui, app: &mut App| {
            show_detail(
                ui,
                app,
                "p1".to_owned(),
                PlaylistKind::Yours,
                "Road Trip".to_owned(),
            );
        };
        let mut state = detail_state("p1", PlaylistKind::Yours);
        state.owned = true;
        state.next = Some("/page-a".to_owned());
        state.total = 4;
        app.playlist_detail = state;

        let output = click_label(&ctx, &mut app, "Play", &draw);
        output.drop_without_applying_deltas();
        let reqs = requests_since(&mut cmd_rx);
        let page_a = reqs
            .iter()
            .find_map(|(id, req)| match req {
                ApiRequest::PlaylistTracks {
                    uuid,
                    next: Some(next),
                } if uuid == "p1" && next == "/page-a" => Some(*id),
                _ => None,
            })
            .expect("first continuation request");
        app.handle_api_event(page_event(
            page_a,
            vec![detail_track(3, "Third Song", Some("item-3"))],
            4,
            Some("/page-b"),
        ));
        let reqs = requests_since(&mut cmd_rx);
        let page_b = reqs
            .iter()
            .find_map(|(id, req)| match req {
                ApiRequest::PlaylistTracks {
                    uuid,
                    next: Some(next),
                } if uuid == "p1" && next == "/page-b" => Some(*id),
                _ => None,
            })
            .expect("second continuation request");
        app.handle_api_event(page_event(
            page_b,
            vec![detail_track(4, "Fourth Song", Some("item-4"))],
            4,
            Some("/page-a"),
        ));

        assert!(!app.playlist_drain_in_progress("p1"));
        assert_eq!(app.queue.len(), 0);
        assert!(
            app.playlist_detail.pagination_incomplete,
            "cycle A -> B -> A must mark pagination incomplete"
        );
        assert!(app.playlist_detail.next.is_none());
        assert!(app.playlist_detail.error.is_some());
        assert!(
            requests_since(&mut cmd_rx).is_empty(),
            "the cycle must stop before re-requesting an already visited link"
        );

        // Owned-list boundary move is refused independently of the UI toggle.
        app.move_playlist_track("p1".to_owned(), 2, false);
        assert!(
            requests_since(&mut cmd_rx).is_empty(),
            "a boundary move must be refused while pagination is incomplete"
        );
        // Whole-playlist actions stay blocked as well.
        let output = click_label(&ctx, &mut app, "Play", &draw);
        output.drop_without_applying_deltas();
        assert_eq!(app.queue.len(), 0);
        assert!(requests_since(&mut cmd_rx).is_empty());
    }

    #[test]
    fn deferred_playlist_play_is_cancelled_by_newer_playback_selection() {
        let dir = tempfile::tempdir().unwrap();
        let (mut app, mut cmd_rx) = test_app(&dir);
        let ctx = egui::Context::default();
        loaded_library(&mut app);
        let draw = |ui: &mut egui::Ui, app: &mut App| {
            show_detail(
                ui,
                app,
                "p1".to_owned(),
                PlaylistKind::Yours,
                "Road Trip".to_owned(),
            );
        };
        app.playlist_detail = detail_state("p1", PlaylistKind::Yours);
        let output = click_label(&ctx, &mut app, "Play", &draw);
        output.drop_without_applying_deltas();
        let reqs = requests_since(&mut cmd_rx);
        let next_id = reqs
            .iter()
            .find_map(|(id, req)| match req {
                ApiRequest::PlaylistTracks {
                    uuid,
                    next: Some(_),
                } if uuid == "p1" => Some(*id),
                _ => None,
            })
            .expect("Play on partial playlist starts draining");
        assert!(app.playlist_drain_in_progress("p1"));

        // A newer explicit playback choice wins over the older deferred Play.
        app.play_now(&[detail_track(99, "Other Song", None)], 0, false);
        assert!(!app.playlist_drain_in_progress("p1"));
        let _ = requests_since(&mut cmd_rx);
        app.handle_api_event(page_event(
            next_id,
            vec![detail_track(3, "Third Song", Some("item-3"))],
            3,
            None,
        ));
        assert_eq!(app.queue.len(), 1);
        assert_eq!(app.queue.current().map(|track| track.id), Some(99));
        let reqs = requests_since(&mut cmd_rx);
        assert!(
            !reqs
                .iter()
                .any(|(_, req)| matches!(req, ApiRequest::ResolveStream { track_id: 1, .. })),
            "the superseded playlist Play must not start: {reqs:?}"
        );
    }

    #[test]
    fn playlist_partial_row_activation_and_shuffle_wait_for_complete_tracks() {
        let draw = |ui: &mut egui::Ui, app: &mut App| {
            show_detail(
                ui,
                app,
                "p1".to_owned(),
                PlaylistKind::Yours,
                "Road Trip".to_owned(),
            );
        };

        // Row activation remembers the chosen row while the remaining page loads.
        let dir = tempfile::tempdir().unwrap();
        let (mut app, mut cmd_rx) = test_app(&dir);
        let ctx = egui::Context::default();
        loaded_library(&mut app);
        app.playlist_detail = detail_state("p1", PlaylistKind::Yours);
        let output = row_double_click(&ctx, &mut app, 2, &draw);
        output.drop_without_applying_deltas();
        let reqs = requests_since(&mut cmd_rx);
        let next_id = reqs
            .iter()
            .find_map(|(id, req)| match req {
                ApiRequest::PlaylistTracks {
                    uuid,
                    next: Some(_),
                } if uuid == "p1" => Some(*id),
                _ => None,
            })
            .expect("row activation must load the remaining page");
        assert_eq!(app.queue.len(), 0);
        app.handle_api_event(page_event(
            next_id,
            vec![detail_track(3, "Third Song", Some("item-3"))],
            3,
            None,
        ));
        assert_eq!(
            app.queue.current().map(|track| track.id),
            Some(2),
            "deferred row activation must start at the activated row"
        );
        assert_eq!(app.queue.len(), 3);
        let reqs = requests_since(&mut cmd_rx);
        assert!(
            reqs.iter()
                .any(|(_, req)| matches!(req, ApiRequest::ResolveStream { track_id: 2, .. }))
        );

        // Shuffle applies to the complete list, not just the loaded prefix.
        let dir_shuffle = tempfile::tempdir().unwrap();
        let (mut app_shuffle, mut rx_shuffle) = test_app(&dir_shuffle);
        let ctx_shuffle = egui::Context::default();
        loaded_library(&mut app_shuffle);
        app_shuffle.playlist_detail = detail_state("p1", PlaylistKind::Yours);
        let output = click_label(&ctx_shuffle, &mut app_shuffle, "Shuffle", &draw);
        output.drop_without_applying_deltas();
        let reqs = requests_since(&mut rx_shuffle);
        let next_id = reqs
            .iter()
            .find_map(|(id, req)| match req {
                ApiRequest::PlaylistTracks {
                    uuid,
                    next: Some(_),
                } if uuid == "p1" => Some(*id),
                _ => None,
            })
            .expect("Shuffle must load the remaining page");
        assert_eq!(app_shuffle.queue.len(), 0);
        app_shuffle.handle_api_event(page_event(
            next_id,
            vec![detail_track(3, "Third Song", Some("item-3"))],
            3,
            None,
        ));
        let mut ids: Vec<u64> = app_shuffle
            .queue
            .playback_order()
            .iter()
            .map(|track| track.id)
            .collect();
        ids.sort();
        assert_eq!(ids, vec![1, 2, 3]);
        assert!(app_shuffle.queue.shuffle_enabled());
    }
}
