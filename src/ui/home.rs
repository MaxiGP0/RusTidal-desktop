//! Home view: greeting header, the local recent-tracks carousel (only when
//! history is non-empty) and the three horizontal mix carousels (Daily Mixes,
//! Discovery Mixes, New Releases).
//!
//! Every visible label comes from [`crate::i18n::strings`]; this module never
//! hardcodes user-facing copy.

use eframe::egui::{self, Align, CornerRadius, Layout, RichText, Sense, Stroke, Vec2};

use crate::api::{Playlist, PlaylistKind};
use crate::app::{App, HomeSection, View};
use crate::covers::CoverSize;
use crate::i18n::{self, Strings};
use crate::queue::QueueTrack;
use crate::ui::controls::{self, ButtonVariant};
use crate::ui::theme;
use crate::ui::widgets;

const HOME_COVER_PX: f32 = 160.0;
const CARD_PADDING: f32 = 10.0;
const CARD_WIDTH: f32 = HOME_COVER_PX + CARD_PADDING * 2.0;
const CARD_TEXT_GAP: f32 = 6.0;
const CARD_HEIGHT: f32 = CARD_PADDING * 2.0 + HOME_COVER_PX + CARD_TEXT_GAP * 2.0 + 42.0;
const CARD_GAP: f32 = 14.0;

/// Stable egui id of a mix card widget (also used by UI tests to focus it).
pub(crate) fn mix_card_id(section: HomeSection, uuid: &str) -> egui::Id {
    egui::Id::unique(("home_mix_card", section.index(), uuid))
}

/// Stable egui id of a recent-track card widget (also used by UI tests).
pub(crate) fn recent_card_id(track_id: u64) -> egui::Id {
    egui::Id::unique(("home_recent_card", track_id))
}

/// Paints the Home view for the signed-in shell.
pub fn show(ui: &mut egui::Ui, app: &mut App) {
    // Covers startup with a stored session and recovery from reconnect; a
    // failed section waits for Retry (or a new Home entry) instead of being
    // re-requested every frame.
    app.ensure_home_loaded();
    let s = i18n::strings(app.lang);
    widgets::page_title(ui, s.home_greeting);
    ui.add_space(18.0);
    egui::ScrollArea::vertical()
        .id_salt("home_sections")
        .auto_shrink([false, false])
        .show(ui, |ui| {
            recent_section(ui, app, s);
            for section in HomeSection::ALL {
                home_section(ui, app, section, s);
            }
        });
}

fn section_title(section: HomeSection, s: &'static Strings) -> &'static str {
    match section {
        HomeSection::Daily => s.home_daily_mixes,
        HomeSection::Discovery => s.home_discovery_mixes,
        HomeSection::NewReleases => s.home_new_releases,
    }
}

/// Card subtitle: localized track count when known, otherwise the playlist
/// description when non-empty.
fn mix_subtitle(playlist: &Playlist, s: &'static Strings) -> String {
    if let Some(count) = playlist.number_of_tracks {
        return s.library_track_count.replace("{count}", &count.to_string());
    }
    playlist
        .description
        .as_deref()
        .map(str::trim)
        .filter(|description| !description.is_empty())
        .map(str::to_owned)
        .unwrap_or_default()
}

fn home_section(ui: &mut egui::Ui, app: &mut App, section: HomeSection, s: &'static Strings) {
    let state = app.home_section(section).clone();
    ui.horizontal(|ui| {
        ui.label(
            RichText::new(section_title(section, s))
                .font(theme::semibold(19.0))
                .color(theme::TEXT),
        );
        if state.loading && state.is_loaded() {
            ui.add_space(4.0);
            ui.add(egui::Spinner::new().size(16.0).color(theme::ACCENT));
        }
    });
    ui.add_space(10.0);

    if state.loading && !state.is_loaded() {
        loading_state(ui, s);
        ui.add_space(20.0);
        return;
    }
    if !state.is_loaded() {
        if let Some(message) = state.error.clone() {
            error_state(ui, app, &message, section, s);
        } else {
            // Defensive: `ensure_home_loaded` normally starts the request, so
            // an untouched section still reads as loading, never as empty.
            loading_state(ui, s);
        }
        ui.add_space(20.0);
        return;
    }
    if let Some(message) = state.error.clone() {
        inline_error(ui, app, &message, section, s);
        ui.add_space(8.0);
    }

    let playlists = state.data.unwrap_or_default();
    if playlists.is_empty() {
        ui.label(
            RichText::new(s.home_section_empty)
                .font(theme::regular(13.5))
                .color(theme::TEXT_SECONDARY),
        );
    } else {
        carousel(ui, app, section, &playlists, s);
    }
    ui.add_space(20.0);
}

fn carousel(
    ui: &mut egui::Ui,
    app: &mut App,
    section: HomeSection,
    playlists: &[Playlist],
    s: &'static Strings,
) {
    egui::ScrollArea::horizontal()
        .id_salt(("home_carousel", section.index()))
        .auto_shrink([false, true])
        .show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing = Vec2::new(CARD_GAP, 0.0);
                for playlist in playlists {
                    let subtitle = mix_subtitle(playlist, s);
                    let response = mix_card(ui, app, section, playlist, &subtitle);
                    if response.clicked() {
                        open_mix(app, playlist);
                    }
                }
            });
        });
}

fn open_mix(app: &mut App, playlist: &Playlist) {
    app.open_view(View::Playlist {
        uuid: playlist.uuid.clone(),
        kind: PlaylistKind::Mix,
        title: playlist.title.clone(),
    });
}

/// Paints one mix card (160×160 cover, truncated title and subtitle) whose
/// whole surface is clickable and keyboard-activatable (Enter when focused).
/// Returns the card response.
fn mix_card(
    ui: &mut egui::Ui,
    app: &mut App,
    section: HomeSection,
    playlist: &Playlist,
    subtitle: &str,
) -> egui::Response {
    let (rect, _) = ui.allocate_exact_size(Vec2::new(CARD_WIDTH, CARD_HEIGHT), Sense::hover());
    let response = ui.interact(rect, mix_card_id(section, &playlist.uuid), Sense::click());
    paint_card_surface(ui, rect, &response);
    card_content(
        ui,
        app,
        rect,
        (
            "home_mix_card_content",
            section.index(),
            playlist.uuid.as_str(),
        ),
        playlist.cover.as_deref(),
        &playlist.title,
        subtitle,
    );
    // Keyboard focus (Tab traversal) can land on cards clipped outside the
    // horizontal carousel viewport; egui ScrollAreas do not scroll to focused
    // widgets on their own, so reveal the newly focused card.
    if response.gained_focus() {
        response.scroll_to_me(None);
    }
    response
}

/// Paints the shared card surface (fill, hairline/focus border, pointer cursor
/// and pressed/hover/focus treatment) behind mix and recent cards.
fn paint_card_surface(ui: &mut egui::Ui, rect: egui::Rect, response: &egui::Response) {
    // The cover and labels sit on top of the card surface (hover-only, never
    // click-sensing), so hover styling follows `contains_pointer`.
    let hovered = response.hovered() || response.contains_pointer();
    if hovered {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    let focused = response.has_focus();
    let painter = ui.painter();
    let radius = CornerRadius::same(theme::RADIUS_XL);
    let fill = if response.is_pointer_button_down_on() {
        theme::ACTIVE_FILL
    } else if hovered || focused {
        theme::SURFACE_ELEVATED
    } else {
        theme::SURFACE
    };
    painter.rect_filled(rect, radius, fill);
    painter.rect_stroke(
        rect,
        radius,
        if focused {
            Stroke::new(1.5, theme::ACCENT)
        } else if hovered {
            Stroke::new(1.0, theme::accent_outline())
        } else {
            Stroke::new(1.0, theme::BORDER)
        },
        egui::StrokeKind::Inside,
    );
}

/// Lays out the shared card content: 160×160 cover, single-line title and
/// optional single-line subtitle.
fn card_content(
    ui: &mut egui::Ui,
    app: &mut App,
    rect: egui::Rect,
    id_salt: impl std::hash::Hash + std::fmt::Debug,
    cover: Option<&str>,
    title: &str,
    subtitle: &str,
) {
    let inner = rect.shrink(CARD_PADDING);
    let mut child = ui.new_child(
        egui::UiBuilder::new()
            .max_rect(inner)
            .layout(Layout::top_down(Align::Min))
            .id_salt(id_salt),
    );
    child.spacing_mut().item_spacing.y = CARD_TEXT_GAP;
    widgets::show_cover(
        &mut child,
        app,
        cover,
        CoverSize::Thumb,
        HOME_COVER_PX,
        f32::from(theme::RADIUS_LG),
    );
    child.add_sized(
        [HOME_COVER_PX, 18.0],
        egui::Label::new(
            RichText::new(title)
                .font(theme::semibold(14.0))
                .color(theme::TEXT),
        )
        .truncate()
        .selectable(false),
    );
    if !subtitle.is_empty() {
        child.add_sized(
            [HOME_COVER_PX, 16.0],
            egui::Label::new(
                RichText::new(subtitle)
                    .font(theme::regular(12.5))
                    .color(theme::TEXT_SECONDARY),
            )
            .truncate()
            .selectable(false),
        );
    }
}

/// Renders the local recent-history carousel when there is at least one entry.
/// With empty history nothing is painted so Home stays unchanged.
fn recent_section(ui: &mut egui::Ui, app: &mut App, s: &'static Strings) {
    // Clone before iterating so playing/clearing while rendering never holds a
    // borrow of `app.config.prefs`.
    let tracks = app.config.prefs.recent_tracks.clone();
    if tracks.is_empty() {
        return;
    }
    ui.horizontal(|ui| {
        ui.label(
            RichText::new(s.home_recent)
                .font(theme::semibold(19.0))
                .color(theme::TEXT),
        );
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            if controls::small_button(ui, s.home_recent_clear, ButtonVariant::Secondary, true)
                .clicked()
            {
                app.home.recent_clear_confirm = true;
            }
        });
    });
    ui.add_space(10.0);
    egui::ScrollArea::horizontal()
        .id_salt("home_recent_carousel")
        .auto_shrink([false, true])
        .show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing = Vec2::new(CARD_GAP, 0.0);
                for track in &tracks {
                    let response = recent_card(ui, app, track);
                    if response.clicked() {
                        app.play_recent_track(track);
                    }
                }
            });
        });
    ui.add_space(20.0);
}

/// Paints one recent-track card reusing the mix-card styling, layout and
/// 160×160 cover. Clicking or pressing Enter while focused plays the track.
fn recent_card(ui: &mut egui::Ui, app: &mut App, track: &QueueTrack) -> egui::Response {
    let (rect, _) = ui.allocate_exact_size(Vec2::new(CARD_WIDTH, CARD_HEIGHT), Sense::hover());
    let response = ui.interact(rect, recent_card_id(track.id), Sense::click());
    paint_card_surface(ui, rect, &response);
    let subtitle = if track.artists.trim().is_empty() {
        track.artist.as_str()
    } else {
        track.artists.as_str()
    };
    card_content(
        ui,
        app,
        rect,
        ("home_recent_card_content", track.id),
        track.cover.as_deref(),
        &track.title,
        subtitle,
    );
    if response.gained_focus() {
        response.scroll_to_me(None);
    }
    response
}

fn loading_state(ui: &mut egui::Ui, s: &'static Strings) {
    ui.horizontal(|ui| {
        ui.add(egui::Spinner::new().size(16.0).color(theme::ACCENT));
        ui.label(
            RichText::new(s.common_loading)
                .font(theme::regular(13.5))
                .color(theme::TEXT_SECONDARY),
        );
    });
    ui.add_space(8.0);
    let available = ui.available_width();
    let count = (((available + CARD_GAP) / (CARD_WIDTH + CARD_GAP)).floor() as usize).clamp(1, 4);
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = CARD_GAP;
        for _ in 0..count {
            let (rect, _) =
                ui.allocate_exact_size(Vec2::new(CARD_WIDTH, CARD_HEIGHT), Sense::hover());
            let painter = ui.painter();
            let radius = CornerRadius::same(theme::RADIUS_XL);
            painter.rect_filled(rect, radius, theme::SURFACE);
            painter.rect_stroke(
                rect,
                radius,
                Stroke::new(1.0, theme::BORDER),
                egui::StrokeKind::Inside,
            );
            let inner = rect.shrink(CARD_PADDING);
            let cover = egui::Rect::from_min_size(inner.min, Vec2::splat(HOME_COVER_PX));
            painter.rect_filled(
                cover,
                CornerRadius::same(theme::RADIUS_LG),
                theme::skeleton(),
            );
            painter.rect_filled(
                egui::Rect::from_min_size(
                    egui::pos2(inner.left(), cover.bottom() + CARD_TEXT_GAP + 3.0),
                    Vec2::new(110.0, 10.0),
                ),
                CornerRadius::same(5),
                theme::skeleton(),
            );
            painter.rect_filled(
                egui::Rect::from_min_size(
                    egui::pos2(inner.left(), cover.bottom() + CARD_TEXT_GAP + 22.0),
                    Vec2::new(70.0, 8.0),
                ),
                CornerRadius::same(4),
                theme::skeleton(),
            );
        }
    });
}

/// Error shown in place of a section that has never loaded (`data == None`).
fn error_state(
    ui: &mut egui::Ui,
    app: &mut App,
    message: &str,
    section: HomeSection,
    s: &'static Strings,
) {
    widgets::error_banner(ui, message, s.common_retry, || {
        app.reload_home_section(section);
    });
}

/// Inline Retry banner shown above cached cards when a reload failed.
fn inline_error(
    ui: &mut egui::Ui,
    app: &mut App,
    message: &str,
    section: HomeSection,
    s: &'static Strings,
) {
    widgets::error_banner(ui, message, s.common_retry, || {
        app.reload_home_section(section);
    });
}

/// Renders the recent-history clear confirmation modal when open. Called once
/// per frame from `ui::show`. Confirming empties and persists the local
/// history; Cancel, Escape and outside clicks dismiss it without deleting.
pub fn show_recent_clear_confirm(ctx: &egui::Context, app: &mut App) {
    if !app.home.recent_clear_confirm {
        return;
    }
    let s = i18n::strings(app.lang);
    let mut confirm = false;
    let mut cancel = false;
    let modal = egui::Modal::new(egui::Id::unique("home_recent_clear_confirm_modal"))
        .frame(widgets::modal_frame())
        .backdrop_color(theme::SCRIM)
        .show(ctx, |ui| {
            ui.set_width(380.0);
            ui.label(
                RichText::new(s.home_recent_clear_title)
                    .font(theme::semibold(19.0))
                    .color(theme::TEXT),
            );
            ui.add_space(8.0);
            ui.add(
                egui::Label::new(
                    RichText::new(s.home_recent_clear_confirm)
                        .font(theme::regular(13.5))
                        .color(theme::TEXT_SECONDARY),
                )
                .wrap(),
            );
            ui.add_space(14.0);
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 8.0;
                if controls::button(ui, s.home_recent_clear_yes, ButtonVariant::Danger, true)
                    .clicked()
                {
                    confirm = true;
                }
                if controls::button(ui, s.common_cancel, ButtonVariant::Secondary, true).clicked() {
                    cancel = true;
                }
            });
        });
    if confirm {
        app.clear_recent_tracks();
        app.home.recent_clear_confirm = false;
    } else if cancel || modal.should_close() {
        app.home.recent_clear_confirm = false;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use eframe::egui::{Pos2, Rect, Shape};

    use crate::api::worker::{ApiRequest, WorkerCmd};
    use crate::api::{ApiError, ApiEvent, ApiHandle, ApiPayload, LOGIN_CANCELLED_CODE};
    use crate::app::{HomeState, LoadState, LoginUiState, PlaybackStatus};
    use crate::config::{self, APP_DIR, Config, ConfigWriter, Paths};
    use crate::i18n::Language;
    use crate::queue::QueueTrack;

    struct HomeEnv {
        app: App,
        cmds: tokio::sync::mpsc::UnboundedReceiver<WorkerCmd>,
    }

    fn test_app(dir: &tempfile::TempDir) -> HomeEnv {
        let paths = Paths::at(
            dir.path().join("roaming").join(APP_DIR),
            dir.path().join("local").join(APP_DIR),
        );
        let (cmds_tx, cmds) = tokio::sync::mpsc::unbounded_channel();
        let (_events_tx, api_rx) = tokio::sync::mpsc::unbounded_channel();
        let writer = ConfigWriter::spawn(paths.clone());
        let config = Config {
            access_token: Some("access".to_owned()),
            refresh_token: Some("refresh".to_owned()),
            expires_at: Some("2030-01-01T00:00:00Z".to_owned()),
            user_id: Some(1),
            ..Config::default()
        };
        let app = App::new_for_tests(
            paths,
            config,
            Language::En,
            ApiHandle { cmds: cmds_tx },
            api_rx,
            writer,
            LoginUiState::Idle,
        );
        HomeEnv { app, cmds }
    }

    fn loaded(data: Vec<Playlist>) -> LoadState<Vec<Playlist>> {
        LoadState {
            data: Some(data),
            loading: false,
            error: None,
        }
    }

    fn mix(uuid: &str, title: &str) -> Playlist {
        Playlist {
            uuid: uuid.to_owned(),
            title: title.to_owned(),
            ..Default::default()
        }
    }

    fn screen_input() -> egui::RawInput {
        egui::RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, egui::vec2(1280.0, 800.0))),
            ..Default::default()
        }
    }

    fn run_frame(ctx: &egui::Context, app: &mut App, input: egui::RawInput) -> egui::FullOutput {
        ctx.run_ui(input, |ui| {
            egui::CentralPanel::default().show(ui, |ui| show(ui, app));
        })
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

    fn has(texts: &[String], needle: &str) -> bool {
        texts.iter().any(|text| text == needle)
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

    fn point_input(pos: Pos2, pressed: bool) -> egui::RawInput {
        let mut input = screen_input();
        if pressed {
            input.events.push(egui::Event::PointerMoved(pos));
        }
        input.events.push(egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: egui::Modifiers::default(),
        });
        input
    }

    #[test]
    fn home_renders_greeting_sections_mix_cards_subtitles_and_empty_state() {
        let dir = tempfile::tempdir().unwrap();
        let mut env = test_app(&dir);
        env.app.home = HomeState {
            daily: loaded(vec![Playlist {
                number_of_tracks: Some(30),
                ..mix("daily-1", "Daily Mix 1")
            }]),
            discovery: loaded(vec![Playlist {
                description: Some("Made for you".to_owned()),
                ..mix("discovery-1", "Discovery Mix 1")
            }]),
            new_releases: loaded(vec![]),
            ..HomeState::default()
        };

        let ctx = egui::Context::default();
        let output = run_frame(&ctx, &mut env.app, screen_input());
        let texts = rendered_texts(&output);
        output.drop_without_applying_deltas();

        for expected in [
            "Welcome back",
            "Daily Mixes",
            "Discovery Mixes",
            "New Releases",
            "Daily Mix 1",
            "30 tracks",
            "Discovery Mix 1",
            "Made for you",
            "No mixes available.",
        ] {
            assert!(has(&texts, expected), "missing {expected:?}: {texts:?}");
        }
        let pos = |needle: &str| texts.iter().position(|t| t == needle).unwrap();
        assert!(pos("Welcome back") < pos("Daily Mixes"));
        assert!(pos("Daily Mixes") < pos("Daily Mix 1"));
        assert!(pos("Daily Mix 1") < pos("Discovery Mixes"));
        assert!(pos("Discovery Mixes") < pos("Discovery Mix 1"));
        assert!(pos("Discovery Mix 1") < pos("New Releases"));
        assert!(pos("New Releases") < pos("No mixes available."));
        assert!(
            env.cmds.try_recv().is_err(),
            "loaded sections must not dispatch requests"
        );

        // Spanish locale renders the localized copy.
        env.app.lang = Language::Es;
        let output = run_frame(&ctx, &mut env.app, screen_input());
        let texts = rendered_texts(&output);
        output.drop_without_applying_deltas();
        for expected in [
            "Hola de nuevo",
            "Mixes diarios",
            "Mixes de descubrimiento",
            "Novedades",
            "30 pistas",
            "No hay mixes disponibles.",
        ] {
            assert!(
                has(&texts, expected),
                "missing Spanish copy {expected:?}: {texts:?}"
            );
        }
    }

    #[test]
    fn home_renders_loading_and_section_errors_and_retry() {
        let dir = tempfile::tempdir().unwrap();
        let mut env = test_app(&dir);
        let message = i18n::strings(env.app.lang).home_load_failed.to_owned();
        env.app.home = HomeState {
            daily: LoadState {
                data: None,
                loading: true,
                error: None,
            },
            discovery: LoadState {
                data: None,
                loading: false,
                error: Some(message.clone()),
            },
            new_releases: LoadState {
                data: None,
                loading: false,
                error: Some(message.clone()),
            },
            ..HomeState::default()
        };

        let ctx = egui::Context::default();
        let output = run_frame(&ctx, &mut env.app, screen_input());
        let texts = rendered_texts(&output);
        let retry_pos = text_center(&output, "Retry").expect("Retry button rendered");
        output.drop_without_applying_deltas();

        for expected in [
            "Daily Mixes",
            "Discovery Mixes",
            "New Releases",
            "Loading…",
            message.as_str(),
        ] {
            assert!(has(&texts, expected), "missing {expected:?}: {texts:?}");
        }
        assert!(
            env.cmds.try_recv().is_err(),
            "failed/loading sections must not auto-retry while rendering"
        );

        // Clicking the first Retry (Discovery) reloads only Discovery.
        let press = run_frame(&ctx, &mut env.app, point_input(retry_pos, true));
        press.drop_without_applying_deltas();
        let release = run_frame(&ctx, &mut env.app, point_input(retry_pos, false));
        release.drop_without_applying_deltas();

        let mut requests = Vec::new();
        while let Ok(WorkerCmd::Request { req, .. }) = env.cmds.try_recv() {
            requests.push(req);
        }
        assert_eq!(requests.len(), 1, "unexpected requests: {requests:?}");
        assert!(matches!(requests[0], ApiRequest::DiscoveryMixes));
        assert!(env.app.home.discovery.loading, "retry starts loading");
        assert!(env.app.home.discovery.error.is_none());
        assert!(
            env.app.home.daily.loading && env.app.home.daily.error.is_none(),
            "the already-loading Daily section is untouched"
        );
        assert!(
            !env.app.home.new_releases.loading && env.app.home.new_releases.error.is_some(),
            "the failed New Releases section is untouched until its own Retry"
        );

        // The reloading section still shows its header and a spinner.
        let output = run_frame(&ctx, &mut env.app, screen_input());
        let texts = rendered_texts(&output);
        output.drop_without_applying_deltas();
        assert!(has(&texts, "Loading…"), "{texts:?}");
        assert!(has(&texts, "Daily Mixes"), "{texts:?}");
    }

    #[test]
    fn home_renders_cached_cards_with_inline_retry_after_failed_reload() {
        let dir = tempfile::tempdir().unwrap();
        let mut env = test_app(&dir);
        let message = i18n::strings(env.app.lang).home_load_failed.to_owned();
        env.app.home = HomeState {
            daily: LoadState {
                data: Some(vec![mix("d1", "Cached Daily")]),
                loading: false,
                error: Some(message.clone()),
            },
            discovery: loaded(vec![]),
            new_releases: loaded(vec![]),
            ..HomeState::default()
        };

        let ctx = egui::Context::default();
        let output = run_frame(&ctx, &mut env.app, screen_input());
        let texts = rendered_texts(&output);
        let retry_pos = text_center(&output, "Retry").expect("Retry button rendered");
        output.drop_without_applying_deltas();
        assert!(has(&texts, "Cached Daily"), "{texts:?}");
        assert!(has(&texts, &message), "{texts:?}");

        // Clicking the inline Retry forces only the Daily section.
        let press = run_frame(&ctx, &mut env.app, point_input(retry_pos, true));
        press.drop_without_applying_deltas();
        let release = run_frame(&ctx, &mut env.app, point_input(retry_pos, false));
        release.drop_without_applying_deltas();

        let mut requests = Vec::new();
        while let Ok(WorkerCmd::Request { req, .. }) = env.cmds.try_recv() {
            requests.push(req);
        }
        assert_eq!(requests.len(), 1, "unexpected requests: {requests:?}");
        assert!(matches!(requests[0], ApiRequest::DailyMixes));
        assert!(env.app.home.daily.loading);
        assert!(env.app.home.daily.error.is_none());
        assert!(
            env.app.home.daily.data.is_some(),
            "cached data stays while the forced reload is in flight"
        );
    }

    #[test]
    fn home_gate_dropped_cached_reload_shows_inline_retry_and_retries() {
        let dir = tempfile::tempdir().unwrap();
        let mut env = test_app(&dir);
        let message = i18n::strings(env.app.lang).home_load_failed.to_owned();
        env.app.home = HomeState {
            daily: LoadState {
                data: None,
                loading: false,
                error: None,
            },
            discovery: loaded(vec![]),
            new_releases: loaded(vec![]),
            ..HomeState::default()
        };

        // Daily loads cached data; then a forced reload is in flight.
        env.app.load_home();
        let mut daily_req = None;
        while let Ok(WorkerCmd::Request { id, req }) = env.cmds.try_recv() {
            match req {
                ApiRequest::DailyMixes => daily_req = Some(id),
                other => panic!("unexpected request: {other:?}"),
            }
        }
        let daily_req = daily_req.expect("DailyMixes initial request");
        env.app.handle_api_event(ApiEvent::Response {
            id: daily_req,
            session_generation: 1,
            result: Ok(ApiPayload::Playlists(vec![mix("cached", "Cached Daily")])),
        });
        assert!(env.app.home.daily.is_loaded());
        env.app.reload_home_section(HomeSection::Daily);
        let mut daily_reload = None;
        while let Ok(WorkerCmd::Request { id, req }) = env.cmds.try_recv() {
            match req {
                ApiRequest::DailyMixes => daily_reload = Some(id),
                other => panic!("unexpected request: {other:?}"),
            }
        }
        let daily_reload = daily_reload.expect("DailyMixes reload request");

        // Starting a device login makes the response gate drop the in-flight
        // reload: the cached section settles with a retryable error.
        env.app.begin_login();
        env.app.handle_api_event(ApiEvent::Response {
            id: daily_reload,
            session_generation: 1,
            result: Err(ApiError::Transport("gate dropped".into())),
        });
        assert!(!env.app.home.daily.loading);
        assert_eq!(env.app.home.daily.error.as_deref(), Some(message.as_str()));
        assert_eq!(env.app.home.daily.data.as_ref().unwrap()[0].uuid, "cached");

        // Restore signed-in state and clear the login worker commands.
        env.app.cancel_login();
        let attempt = env.app.login_attempt.expect("login attempt");
        env.app.handle_api_event(ApiEvent::LoginFinished {
            attempt_id: attempt,
            result: Err(LOGIN_CANCELLED_CODE.to_owned()),
        });
        assert!(env.app.signed_in());
        while env.cmds.try_recv().is_ok() {}

        // The cached card and inline error banner with Retry are rendered.
        let ctx = egui::Context::default();
        let output = run_frame(&ctx, &mut env.app, screen_input());
        let texts = rendered_texts(&output);
        let retry_pos = text_center(&output, "Retry").expect("inline Retry button rendered");
        output.drop_without_applying_deltas();
        assert!(has(&texts, "Cached Daily"), "{texts:?}");
        assert!(has(&texts, &message), "{texts:?}");
        assert!(
            env.cmds.try_recv().is_err(),
            "inline Retry waits for an explicit click"
        );

        // Clicking Retry clears the error, keeps cached data and reloads Daily.
        let press = run_frame(&ctx, &mut env.app, point_input(retry_pos, true));
        press.drop_without_applying_deltas();
        let release = run_frame(&ctx, &mut env.app, point_input(retry_pos, false));
        release.drop_without_applying_deltas();
        let mut requests = Vec::new();
        while let Ok(WorkerCmd::Request { req, .. }) = env.cmds.try_recv() {
            requests.push(req);
        }
        assert_eq!(requests.len(), 1, "unexpected requests: {requests:?}");
        assert!(matches!(requests[0], ApiRequest::DailyMixes));
        assert!(env.app.home.daily.loading);
        assert!(env.app.home.daily.error.is_none());
        assert_eq!(env.app.home.daily.data.as_ref().unwrap()[0].uuid, "cached");
    }

    #[test]
    fn home_card_pointer_click_and_keyboard_enter_open_playlist_view() {
        let dir = tempfile::tempdir().unwrap();
        let mut env = test_app(&dir);
        env.app.home = HomeState {
            daily: loaded(vec![mix("mix-1", "Daily Mix 1")]),
            discovery: loaded(vec![]),
            new_releases: loaded(vec![]),
            ..HomeState::default()
        };

        let ctx = egui::Context::default();
        let output = run_frame(&ctx, &mut env.app, screen_input());
        let title_pos = text_center(&output, "Daily Mix 1").expect("card title must be rendered");
        output.drop_without_applying_deltas();

        // Pointer press + release over the card title opens the Mix playlist.
        let press = run_frame(&ctx, &mut env.app, point_input(title_pos, true));
        press.drop_without_applying_deltas();
        assert_eq!(env.app.view, View::Home, "press alone must not navigate");
        let release = run_frame(&ctx, &mut env.app, point_input(title_pos, false));
        release.drop_without_applying_deltas();
        assert_eq!(
            env.app.view,
            View::Playlist {
                uuid: "mix-1".to_owned(),
                kind: PlaylistKind::Mix,
                title: "Daily Mix 1".to_owned(),
            }
        );
        assert_eq!(env.app.nav_stack, vec![View::Home]);

        // Keyboard activation (Enter on the focused card) does the same.
        env.app.view = View::Home;
        env.app.nav_stack.clear();
        let card_id = mix_card_id(HomeSection::Daily, "mix-1");
        ctx.memory_mut(|memory| memory.request_focus(card_id));
        let output = run_frame(&ctx, &mut env.app, screen_input());
        output.drop_without_applying_deltas();
        let mut enter = screen_input();
        enter.events.push(egui::Event::Key {
            key: egui::Key::Enter,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::default(),
        });
        let output = run_frame(&ctx, &mut env.app, enter);
        output.drop_without_applying_deltas();
        assert_eq!(
            env.app.view,
            View::Playlist {
                uuid: "mix-1".to_owned(),
                kind: PlaylistKind::Mix,
                title: "Daily Mix 1".to_owned(),
            },
            "Enter on the focused card must activate it"
        );
    }

    #[test]
    fn home_focused_clipped_card_scrolls_into_view() {
        let dir = tempfile::tempdir().unwrap();
        let mut env = test_app(&dir);
        let cards: Vec<Playlist> = (0..12)
            .map(|i| mix(&format!("mix-{i}"), &format!("Mix {i}")))
            .collect();
        env.app.home = HomeState {
            daily: loaded(cards),
            discovery: loaded(vec![]),
            new_releases: loaded(vec![]),
            ..HomeState::default()
        };

        let ctx = egui::Context::default();
        // Initial frame registers all twelve cards; the last one sits beyond
        // the 1280 px viewport (clipped/not painted).
        let output = run_frame(&ctx, &mut env.app, screen_input());
        assert!(
            text_center(&output, "Mix 11").is_none(),
            "last card must start clipped outside the visible viewport"
        );
        output.drop_without_applying_deltas();

        // Tab traversal reaches the clipped last card: each press moves focus
        // to the next card. Once the last card gains focus its carousel must
        // scroll so the focused card is visible.
        let last_id = mix_card_id(HomeSection::Daily, "mix-11");
        let mut reached_last = false;
        for _ in 0..24 {
            let mut tab = screen_input();
            tab.events.push(egui::Event::Key {
                key: egui::Key::Tab,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: egui::Modifiers::default(),
            });
            let output = run_frame(&ctx, &mut env.app, tab);
            output.drop_without_applying_deltas();
            if ctx.memory(|memory| memory.has_focus(last_id)) {
                reached_last = true;
                break;
            }
        }
        assert!(
            reached_last,
            "Tab traversal should reach the clipped last card"
        );

        // Let the scroll animation settle (default egui animation is up to
        // 0.3 s at ~60 fps), then the focused last card must be painted inside
        // the viewport (not culled offscreen at ~2080 px).
        let mut settled_pos = None;
        let mut last_seen = None;
        for _ in 0..90 {
            let output = run_frame(&ctx, &mut env.app, screen_input());
            if let Some(pos) = text_center(&output, "Mix 11") {
                last_seen = Some(pos);
                if pos.x > 8.0 && pos.x < 1272.0 && pos.y > 0.0 && pos.y < 800.0 {
                    settled_pos = Some(pos);
                    output.drop_without_applying_deltas();
                    break;
                }
            }
            output.drop_without_applying_deltas();
        }
        assert!(ctx.memory(|memory| memory.has_focus(last_id)));
        assert!(
            settled_pos.is_some(),
            "focused clipped card must scroll inside the viewport; last seen at {last_seen:?}"
        );
    }

    #[test]
    fn home_render_ensures_untouched_sections_load_once_without_looping() {
        let dir = tempfile::tempdir().unwrap();
        let mut env = test_app(&dir);

        let ctx = egui::Context::default();
        let output = run_frame(&ctx, &mut env.app, screen_input());
        let texts = rendered_texts(&output);
        output.drop_without_applying_deltas();
        for expected in [
            "Welcome back",
            "Daily Mixes",
            "Discovery Mixes",
            "New Releases",
        ] {
            assert!(has(&texts, expected), "missing {expected:?}: {texts:?}");
        }
        assert!(has(&texts, "Loading…"), "{texts:?}");
        let mut requests = Vec::new();
        while let Ok(WorkerCmd::Request { req, .. }) = env.cmds.try_recv() {
            requests.push(req);
        }
        assert_eq!(requests.len(), 3, "unexpected requests: {requests:?}");
        assert!(requests.iter().any(|r| matches!(r, ApiRequest::DailyMixes)));
        assert!(
            requests
                .iter()
                .any(|r| matches!(r, ApiRequest::DiscoveryMixes))
        );
        assert!(
            requests
                .iter()
                .any(|r| matches!(r, ApiRequest::NewReleaseMixes))
        );
        for section in HomeSection::ALL {
            assert!(env.app.home_section(section).loading);
        }

        // Later frames keep showing the in-flight state without duplicate
        // requests.
        for _ in 0..3 {
            let output = run_frame(&ctx, &mut env.app, screen_input());
            output.drop_without_applying_deltas();
        }
        assert!(
            env.cmds.try_recv().is_err(),
            "rendering must not duplicate in-flight mix requests"
        );
    }

    #[test]
    fn home_handles_long_titles_descriptions_and_empty_titles_without_panicking() {
        let dir = tempfile::tempdir().unwrap();
        let mut env = test_app(&dir);
        let long_title = format!("Long Title {}", "Very ".repeat(80));
        let long_description = "Description ".repeat(120);
        env.app.home = HomeState {
            daily: loaded(vec![
                Playlist {
                    description: Some(long_description.clone()),
                    ..mix("long", &long_title)
                },
                mix("empty-title", ""),
            ]),
            discovery: loaded(vec![]),
            new_releases: loaded(vec![]),
            ..HomeState::default()
        };

        let ctx = egui::Context::default();
        let output = run_frame(&ctx, &mut env.app, screen_input());
        let texts = rendered_texts(&output);
        // Galleys keep the original text for accessibility/copying; visual
        // truncation shows in the laid-out single-row galley width.
        fn text_galleys(output: &egui::FullOutput) -> Vec<(String, Vec2, usize)> {
            fn walk(shape: &Shape, out: &mut Vec<(String, Vec2, usize)>) {
                match shape {
                    Shape::Text(text) => out.push((
                        text.galley.text().to_owned(),
                        text.galley.size(),
                        text.galley.rows.len(),
                    )),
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
        let galleys = text_galleys(&output);
        output.drop_without_applying_deltas();

        assert!(has(&texts, "Daily Mixes"), "{texts:?}");
        for prefix in ["Long Title", "Description"] {
            let (_, size, rows) = galleys
                .iter()
                .find(|(text, _, _)| text.starts_with(prefix))
                .unwrap_or_else(|| panic!("{prefix:?} text must render: {texts:?}"));
            assert_eq!(*rows, 1, "{prefix:?} must stay on a single line");
            assert!(
                size.x <= HOME_COVER_PX + 0.5,
                "{prefix:?} must be clipped to the card width, got {}",
                size.x
            );
        }
        // The empty-title card still renders its placeholder/layout and the
        // remaining sections without panicking.
        assert!(has(&texts, "Discovery Mixes"), "{texts:?}");
        assert!(has(&texts, "New Releases"), "{texts:?}");
    }

    fn empty_home() -> HomeState {
        HomeState {
            daily: loaded(vec![]),
            discovery: loaded(vec![]),
            new_releases: loaded(vec![]),
            ..HomeState::default()
        }
    }

    fn recent_track(id: u64, title: &str, artists: &str, artist: &str) -> QueueTrack {
        QueueTrack {
            id,
            title: title.to_owned(),
            artists: artists.to_owned(),
            artist: artist.to_owned(),
            album: "Recent Album".to_owned(),
            duration: 200,
            ..QueueTrack::default()
        }
    }

    fn drain_requests(
        cmds: &mut tokio::sync::mpsc::UnboundedReceiver<WorkerCmd>,
    ) -> Vec<ApiRequest> {
        let mut requests = Vec::new();
        while let Ok(WorkerCmd::Request { req, .. }) = cmds.try_recv() {
            requests.push(req);
        }
        requests
    }

    /// Renders Home plus the overlay modals that `ui::show` draws on top.
    fn run_modal_frame(
        ctx: &egui::Context,
        app: &mut App,
        input: egui::RawInput,
    ) -> egui::FullOutput {
        ctx.run_ui(input, |ui| {
            egui::CentralPanel::default().show(ui, |ui| show(ui, app));
            show_recent_clear_confirm(ui.ctx(), app);
        })
    }

    fn click_point(
        ctx: &egui::Context,
        app: &mut App,
        pos: Pos2,
        with_modal: bool,
    ) -> egui::FullOutput {
        let frame = |ctx: &egui::Context, app: &mut App, input| {
            if with_modal {
                run_modal_frame(ctx, app, input)
            } else {
                run_frame(ctx, app, input)
            }
        };
        let press = frame(ctx, app, point_input(pos, true));
        press.drop_without_applying_deltas();
        frame(ctx, app, point_input(pos, false))
    }

    #[test]
    fn home_recent_section_renders_cards_and_plays_on_click_and_enter() {
        let dir = tempfile::tempdir().unwrap();
        let mut env = test_app(&dir);
        env.app.home = empty_home();
        let ctx = egui::Context::default();

        // Empty recents leaves Home unchanged: no section header or clear button.
        let output = run_frame(&ctx, &mut env.app, screen_input());
        let texts = rendered_texts(&output);
        output.drop_without_applying_deltas();
        assert!(!has(&texts, "Recent"), "{texts:?}");
        assert!(!has(&texts, "Clear"), "{texts:?}");

        let first = recent_track(101, "Recent One", "Artist A", "Artist A");
        let second = recent_track(102, "Recent Two", "   ", "Artist B");
        env.app.config.prefs.recent_tracks = vec![first, second];

        let output = run_frame(&ctx, &mut env.app, screen_input());
        let texts = rendered_texts(&output);
        let first_pos = text_center(&output, "Recent One");
        output.drop_without_applying_deltas();
        let first_pos = first_pos.expect("recent card title must be rendered");
        for expected in [
            "Recent",
            "Clear",
            "Recent One",
            "Artist A",
            "Recent Two",
            "Artist B",
        ] {
            assert!(has(&texts, expected), "missing {expected:?}: {texts:?}");
        }
        let pos = |needle: &str| texts.iter().position(|t| t == needle).unwrap();
        assert!(pos("Welcome back") < pos("Recent"));
        assert!(pos("Recent") < pos("Recent One"));
        assert!(pos("Recent One") < pos("Daily Mixes"));
        assert!(pos("Recent Two") < pos("Daily Mixes"));

        // Pointer press + release over the card plays that recent track alone.
        let press = run_frame(&ctx, &mut env.app, point_input(first_pos, true));
        press.drop_without_applying_deltas();
        assert_eq!(
            env.app.queue.current().map(|t| t.id),
            None,
            "press alone must not start playback"
        );
        let release = run_frame(&ctx, &mut env.app, point_input(first_pos, false));
        release.drop_without_applying_deltas();
        assert_eq!(env.app.queue.current().map(|t| t.id), Some(101));
        assert_eq!(env.app.playback.status, PlaybackStatus::Loading);
        let requests = drain_requests(&mut env.cmds);
        assert!(
            requests
                .iter()
                .any(|req| matches!(req, ApiRequest::ResolveStream { track_id: 101, .. })),
            "clicking a recent card must request its stream: {requests:?}"
        );

        // Keyboard activation (Enter on the focused card) does the same.
        let card_id = recent_card_id(102);
        ctx.memory_mut(|memory| memory.request_focus(card_id));
        let output = run_frame(&ctx, &mut env.app, screen_input());
        output.drop_without_applying_deltas();
        let mut enter = screen_input();
        enter.events.push(egui::Event::Key {
            key: egui::Key::Enter,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::default(),
        });
        let output = run_frame(&ctx, &mut env.app, enter);
        output.drop_without_applying_deltas();
        assert_eq!(
            env.app.queue.current().map(|t| t.id),
            Some(102),
            "Enter on the focused recent card must play it"
        );
        assert_eq!(env.app.playback.status, PlaybackStatus::Loading);
        let requests = drain_requests(&mut env.cmds);
        assert!(
            requests
                .iter()
                .any(|req| matches!(req, ApiRequest::ResolveStream { track_id: 102, .. })),
            "Enter on a recent card must request its stream: {requests:?}"
        );

        // Clearing recents hides the section again.
        env.app.config.prefs.recent_tracks.clear();
        let output = run_frame(&ctx, &mut env.app, screen_input());
        let texts = rendered_texts(&output);
        output.drop_without_applying_deltas();
        assert!(!has(&texts, "Recent"), "{texts:?}");
        assert!(!has(&texts, "Clear"), "{texts:?}");
    }

    #[test]
    fn home_recent_clear_requires_confirmation() {
        let dir = tempfile::tempdir().unwrap();
        let mut env = test_app(&dir);
        env.app.home = empty_home();
        env.app.config.prefs.recent_tracks = vec![
            recent_track(201, "Kept One", "Artist A", "Artist A"),
            recent_track(202, "Kept Two", "Artist B", "Artist B"),
        ];
        config::save_config(&env.app.paths, &env.app.config).unwrap();
        let ctx = egui::Context::default();

        // Clicking "Clear" opens the confirmation without deleting anything.
        let output = run_frame(&ctx, &mut env.app, screen_input());
        let clear_pos = text_center(&output, "Clear");
        output.drop_without_applying_deltas();
        let clear_pos = clear_pos.expect("clear button must be rendered");
        let output = click_point(&ctx, &mut env.app, clear_pos, false);
        output.drop_without_applying_deltas();
        assert!(env.app.home.recent_clear_confirm);
        assert_eq!(env.app.config.prefs.recent_tracks.len(), 2);

        // A newly created modal Area is invisible on its first frame: prime it.
        run_modal_frame(&ctx, &mut env.app, screen_input()).drop_without_applying_deltas();
        let output = run_modal_frame(&ctx, &mut env.app, screen_input());
        let texts = rendered_texts(&output);
        let cancel_pos = text_center(&output, "Cancel");
        output.drop_without_applying_deltas();
        let cancel_pos = cancel_pos
            .unwrap_or_else(|| panic!("cancel button must be rendered in the modal: {texts:?}"));
        for expected in [
            "Clear recent tracks?",
            i18n::strings(Language::En).home_recent_clear_confirm,
            "Yes, clear",
            "Cancel",
        ] {
            assert!(
                has(&texts, expected),
                "missing modal copy {expected:?}: {texts:?}"
            );
        }

        // Cancel closes the modal and keeps the history.
        let output = click_point(&ctx, &mut env.app, cancel_pos, true);
        output.drop_without_applying_deltas();
        assert!(!env.app.home.recent_clear_confirm);
        assert_eq!(env.app.config.prefs.recent_tracks.len(), 2);

        // Reopen, then Escape (handle_escape) also keeps the history.
        let output = run_frame(&ctx, &mut env.app, screen_input());
        let clear_pos = text_center(&output, "Clear");
        output.drop_without_applying_deltas();
        let clear_pos = clear_pos.expect("clear button must be rendered");
        let output = click_point(&ctx, &mut env.app, clear_pos, false);
        output.drop_without_applying_deltas();
        assert!(env.app.home.recent_clear_confirm);
        assert!(env.app.handle_escape());
        assert!(!env.app.home.recent_clear_confirm);
        assert_eq!(env.app.config.prefs.recent_tracks.len(), 2);

        // Reopen and confirm: history is emptied, modal closes and persists.
        let output = run_frame(&ctx, &mut env.app, screen_input());
        let clear_pos = text_center(&output, "Clear");
        output.drop_without_applying_deltas();
        let clear_pos = clear_pos.expect("clear button must be rendered");
        let output = click_point(&ctx, &mut env.app, clear_pos, false);
        output.drop_without_applying_deltas();
        assert!(env.app.home.recent_clear_confirm);

        run_modal_frame(&ctx, &mut env.app, screen_input()).drop_without_applying_deltas();
        let output = run_modal_frame(&ctx, &mut env.app, screen_input());
        let yes_pos = text_center(&output, "Yes, clear");
        output.drop_without_applying_deltas();
        let yes_pos = yes_pos.expect("confirm button must be rendered in the modal");
        let output = click_point(&ctx, &mut env.app, yes_pos, true);
        output.drop_without_applying_deltas();
        assert!(env.app.config.prefs.recent_tracks.is_empty());
        assert!(!env.app.home.recent_clear_confirm);
        env.app.flush_config().unwrap();
        let disk = config::load_config(&env.app.paths);
        assert!(disk.prefs.recent_tracks.is_empty());

        let output = run_modal_frame(&ctx, &mut env.app, screen_input());
        let texts = rendered_texts(&output);
        output.drop_without_applying_deltas();
        assert!(!has(&texts, "Clear recent tracks?"), "{texts:?}");
        assert!(!has(&texts, "Recent"), "{texts:?}");
        assert!(!has(&texts, "Clear"), "{texts:?}");
    }
}
