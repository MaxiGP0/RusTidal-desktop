//! Login view: OAuth device flow embedded in the shell content area.

use eframe::egui::{self, Align, CornerRadius, Layout, Margin, RichText, Stroke, Vec2};

use crate::api::{
    ACCESS_DENIED_CODE, EXPIRED_CODE, INCOMPLETE_SESSION_CODE, INVALID_DEVICE_LIFETIME_CODE,
};
use crate::app::{App, LoginUiState};
use crate::i18n::{self, Strings};
use crate::ui::controls::{self, ButtonVariant};
use crate::ui::theme;

const LOGIN_CARD_MAX_INNER_WIDTH: f32 = 420.0;
const LOGIN_CARD_WIDE_PADDING_X: i8 = 32;
const LOGIN_CARD_NARROW_PADDING_X: i8 = 16;
const LOGIN_CARD_WIDE_THRESHOLD: f32 =
    LOGIN_CARD_MAX_INNER_WIDTH + 2.0 * LOGIN_CARD_WIDE_PADDING_X as f32 + 16.0;

/// Returns `(inner_width, horizontal_padding)` for the login card so it never
/// exceeds the available central width (456 pt at the 1024 px minimum window).
pub(crate) fn login_card_layout(available_width: f32) -> (f32, i8) {
    let available = available_width.max(0.0);
    let padding_x = if available >= LOGIN_CARD_WIDE_THRESHOLD {
        LOGIN_CARD_WIDE_PADDING_X
    } else {
        LOGIN_CARD_NARROW_PADDING_X
    };
    let inner = (available - 2.0 * padding_x as f32).clamp(0.0, LOGIN_CARD_MAX_INNER_WIDTH);
    (inner, padding_x)
}

/// Localized message for the error states; `None` while no error is shown.
///
/// The worker emits language-neutral codes (`expired_token`,
/// `access_denied`, `incomplete_session`) for the known outcomes; any other
/// text is a raw diagnostic message shown as-is.
pub(crate) fn status_message<'a>(state: &'a LoginUiState, s: &'a Strings) -> Option<&'a str> {
    match state {
        LoginUiState::Expired(detail) => Some(match detail.as_str() {
            "" | EXPIRED_CODE => s.login_expired,
            ACCESS_DENIED_CODE => s.login_denied,
            INCOMPLETE_SESSION_CODE => s.login_incomplete,
            INVALID_DEVICE_LIFETIME_CODE => s.login_invalid_lifetime,
            other => other,
        }),
        LoginUiState::Failed(detail) => Some(if detail.is_empty() {
            s.login_cancelled
        } else {
            detail.as_str()
        }),
        _ => None,
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum LoginAction {
    None,
    Begin,
    Cancel,
}

/// Paints the Login view. Auto-starts the device flow the first time the view
/// is shown while idle and signed out.
pub fn show(ui: &mut egui::Ui, app: &mut App) {
    let _ = app.poll_session_expiry();
    let s = i18n::strings(app.lang);

    // While a stored session is reconnecting/validating (e.g. expired token
    // offline), do not auto-start a new device flow: background recovery signs
    // in without re-login. Once a rejection is confirmed the session is no
    // longer reconnect-pending and the normal flow/Retry starts.
    if !app.session_usable() && app.login == LoginUiState::Idle && !app.session_reconnecting {
        app.begin_login();
    }

    let mut action = LoginAction::None;
    ui.vertical_centered(|ui| {
        ui.add_space(22.0);
        let (logo_rect, _) = ui.allocate_exact_size(Vec2::splat(64.0), egui::Sense::hover());
        ui.put(
            logo_rect,
            egui::Image::from_bytes(
                "bytes://rustidal-login-logo.png",
                include_bytes!("../../assets/icon.png"),
            )
            .fit_to_exact_size(Vec2::splat(64.0))
            .corner_radius(CornerRadius::same(16)),
        );
        ui.painter().rect_stroke(
            logo_rect,
            CornerRadius::same(16),
            Stroke::new(1.0, theme::BORDER_STRONG),
            egui::StrokeKind::Inside,
        );
        ui.add_space(12.0);
        ui.label(
            RichText::new(s.login_title)
                .font(theme::semibold(26.0))
                .color(theme::TEXT),
        );
        ui.add_space(18.0);

        let (card_inner_width, padding_x) = login_card_layout(ui.available_width());
        egui::Frame::new()
            .fill(theme::SURFACE)
            .stroke(Stroke::new(1.0, theme::BORDER_STRONG))
            .corner_radius(CornerRadius::same(theme::RADIUS_XL))
            .shadow(theme::card_shadow())
            .inner_margin(Margin::symmetric(padding_x, 28))
            .show(ui, |ui| {
                ui.set_width(card_inner_width);
                ui.vertical_centered(|ui| match &app.login {
                    LoginUiState::Idle => {
                        if app.session_reconnecting {
                            spinner_row(ui, s.common_loading);
                        }
                    }
                    LoginUiState::Requesting => {
                        spinner_row(ui, s.common_loading);
                        ui.add_space(18.0);
                        if secondary_button(ui, s.login_cancel).clicked() {
                            action = LoginAction::Cancel;
                        }
                    }
                    LoginUiState::Waiting { user_code, url } => {
                        ui.label(
                            RichText::new(user_code.as_str())
                                .font(theme::semibold(46.0))
                                .color(theme::ACCENT),
                        );
                        ui.add_space(10.0);
                        ui.add(
                            egui::Label::new(
                                RichText::new(url.as_str())
                                    .font(theme::regular(13.5))
                                    .color(theme::TEXT_SECONDARY),
                            )
                            .wrap(),
                        );
                        ui.add_space(18.0);
                        if primary_button(ui, s.login_open_browser, true).clicked()
                            && let Err(err) = open::that(url)
                        {
                            tracing::warn!("no se pudo abrir el navegador: {err}");
                        }
                        ui.add_space(18.0);
                        spinner_row(ui, s.login_waiting);
                        ui.add_space(18.0);
                        if secondary_button(ui, s.login_cancel).clicked() {
                            action = LoginAction::Cancel;
                        }
                    }
                    LoginUiState::Cancelling => {
                        spinner_row(ui, s.login_cancelling);
                    }
                    LoginUiState::Saving => {
                        spinner_row(ui, s.login_saving);
                    }
                    LoginUiState::Expired(_) | LoginUiState::Failed(_) => {
                        let message = status_message(&app.login, s).unwrap_or_default().to_owned();
                        ui.label(
                            RichText::new(message)
                                .font(theme::regular(15.0))
                                .color(theme::ERROR),
                        );
                        ui.add_space(18.0);
                        if primary_button(ui, s.login_retry, true).clicked() {
                            action = LoginAction::Begin;
                        }
                    }
                });
            });
    });

    match action {
        LoginAction::Begin => app.begin_login(),
        LoginAction::Cancel => app.cancel_login(),
        LoginAction::None => {}
    }
}

fn spinner_row(ui: &mut egui::Ui, label: &str) {
    let font = theme::regular(14.5);
    let galley = ui
        .painter()
        .layout_no_wrap(label.to_owned(), font.clone(), theme::TEXT_SECONDARY);
    let spinner_size = 18.0;
    let gap = ui.spacing().item_spacing.x;
    let width = spinner_size + gap + galley.size().x;
    let height = spinner_size.max(galley.size().y);
    ui.allocate_ui_with_layout(
        Vec2::new(width, height),
        Layout::left_to_right(Align::Center),
        |ui| {
            ui.add(egui::Spinner::new().size(spinner_size).color(theme::ACCENT));
            ui.label(RichText::new(label).font(font).color(theme::TEXT_SECONDARY));
        },
    );
}

fn primary_button(ui: &mut egui::Ui, label: &str, enabled: bool) -> egui::Response {
    controls::button(ui, label, ButtonVariant::Primary, enabled)
}

fn secondary_button(ui: &mut egui::Ui, label: &str) -> egui::Response {
    controls::button(ui, label, ButtonVariant::Secondary, true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::i18n::{Language, strings};
    use crate::ui::shell::{CONTENT_MARGIN, RIGHT_PANEL_WIDTH, SIDEBAR_WIDTH};

    #[test]
    fn login_error_messages_localize_known_codes() {
        let es = strings(Language::Es);
        let en = strings(Language::En);

        assert_eq!(
            status_message(&LoginUiState::Expired("expired_token".into()), en),
            Some(en.login_expired)
        );
        assert_eq!(
            status_message(&LoginUiState::Expired(String::new()), es),
            Some(es.login_expired)
        );
        assert_eq!(
            status_message(&LoginUiState::Expired("access_denied".into()), en),
            Some(en.login_denied)
        );
        assert_eq!(
            status_message(&LoginUiState::Expired("incomplete_session".into()), es),
            Some(es.login_incomplete)
        );
        assert_eq!(
            status_message(&LoginUiState::Expired("invalid_device_lifetime".into()), en),
            Some(en.login_invalid_lifetime)
        );
        assert_ne!(
            en.login_invalid_lifetime,
            strings(Language::En).login_expired,
            "invalid-lifetime message must be distinct from expired-code copy"
        );
        assert_eq!(
            status_message(&LoginUiState::Expired("network error".into()), en),
            Some("network error")
        );
        assert_eq!(
            status_message(&LoginUiState::Failed(String::new()), es),
            Some(es.login_cancelled)
        );
        assert_eq!(
            status_message(&LoginUiState::Failed("detalle".into()), en),
            Some("detalle")
        );
        assert_eq!(status_message(&LoginUiState::Idle, en), None);
        assert_eq!(status_message(&LoginUiState::Requesting, en), None);
        assert_eq!(status_message(&LoginUiState::Cancelling, en), None);
        assert_eq!(status_message(&LoginUiState::Saving, en), None);
        assert_eq!(
            status_message(
                &LoginUiState::Waiting {
                    user_code: "ABCD".into(),
                    url: "https://link.tidal.com/ABCD".into(),
                },
                en,
            ),
            None
        );
    }

    #[test]
    fn login_view_reports_worker_unavailable_instead_of_staying_requesting() {
        let dir = tempfile::tempdir().unwrap();
        let paths = crate::config::Paths::at(
            dir.path().join("roaming").join(crate::config::APP_DIR),
            dir.path().join("local").join(crate::config::APP_DIR),
        );
        let (cmds, cmd_rx) = tokio::sync::mpsc::unbounded_channel();
        let (_event_tx, api_rx) = tokio::sync::mpsc::unbounded_channel();
        let config_writer = crate::config::ConfigWriter::spawn(paths.clone());
        let mut app = App::new_for_tests(
            paths,
            crate::config::Config::default(),
            Language::En,
            crate::api::ApiHandle { cmds },
            api_rx,
            config_writer,
            LoginUiState::Idle,
        );
        // Simulate a dead worker: its command receiver is gone.
        drop(cmd_rx);

        let ctx = egui::Context::default();
        let output = ctx.run_ui(egui::RawInput::default(), |ui| app.show_login(ui));
        output.drop_without_applying_deltas();

        assert_eq!(
            app.login,
            LoginUiState::Failed(strings(Language::En).login_worker_unavailable.to_owned())
        );
        assert_eq!(app.login_attempt, None);
    }

    #[test]
    fn login_card_fits_the_minimum_window_and_wide_windows() {
        let central_closed_1024 = 1024.0 - SIDEBAR_WIDTH - 2.0 * CONTENT_MARGIN as f32;
        assert_eq!(central_closed_1024, 736.0);
        let (inner, padding) = login_card_layout(central_closed_1024);
        assert!(inner + 2.0 * padding as f32 <= central_closed_1024);
        assert_eq!(padding, LOGIN_CARD_WIDE_PADDING_X);
        assert_eq!(inner, LOGIN_CARD_MAX_INNER_WIDTH);

        // With the 340 px right panel open at the minimum window width the
        // login card still fits the remaining central width.
        let central_open_1024 =
            1024.0 - SIDEBAR_WIDTH - RIGHT_PANEL_WIDTH - 2.0 * CONTENT_MARGIN as f32;
        assert_eq!(central_open_1024, 396.0);
        let (inner, padding) = login_card_layout(central_open_1024);
        assert!(inner + 2.0 * padding as f32 <= central_open_1024);
        assert_eq!(padding, LOGIN_CARD_NARROW_PADDING_X);
        assert!(
            inner >= 360.0,
            "code and buttons still fit with the panel open"
        );

        let central_at_1280 =
            1280.0 - SIDEBAR_WIDTH - RIGHT_PANEL_WIDTH - 2.0 * CONTENT_MARGIN as f32;
        let (inner, padding) = login_card_layout(central_at_1280);
        assert_eq!(inner, LOGIN_CARD_MAX_INNER_WIDTH);
        assert_eq!(padding, LOGIN_CARD_WIDE_PADDING_X);
        assert!(inner + 2.0 * padding as f32 <= central_at_1280);

        for available in [320.0_f32, 400.0, 456.0, 600.0, 2000.0] {
            let (inner, padding) = login_card_layout(available);
            assert!(
                inner + 2.0 * padding as f32 <= available.max(0.0) + 0.001,
                "card must fit within {available} pt"
            );
            assert!(inner > 0.0);
        }
    }
}
