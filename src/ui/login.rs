//! Login view: OAuth device flow embedded in the shell content area.

use eframe::egui::{self, Align, CornerRadius, Layout, Margin, RichText, Vec2};

use crate::app::{App, LoginUiState};
use crate::i18n::{self, Strings};
use crate::ui::theme;

/// Localized message for the error states; `None` while no error is shown.
///
/// The worker emits language-neutral codes (`expired_token`,
/// `access_denied`) for the known OAuth outcomes; any other text is a raw
/// diagnostic message shown as-is.
pub(crate) fn status_message<'a>(state: &'a LoginUiState, s: &'a Strings) -> Option<&'a str> {
    match state {
        LoginUiState::Expired(detail) => Some(match detail.as_str() {
            "" | "expired_token" => s.login_expired,
            "access_denied" => s.login_denied,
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

/// Paints the Login view. Auto-starts the device flow the first time the view
/// is shown while idle and signed out.
pub fn show(ui: &mut egui::Ui, app: &mut App) {
    let s = i18n::strings(app.lang);

    if !app.signed_in() && app.login == LoginUiState::Idle {
        app.login = LoginUiState::Requesting;
        app.api.start_login();
    }

    let state = app.login.clone();
    ui.vertical_centered(|ui| {
        ui.add_space(36.0);
        ui.label(
            RichText::new(s.login_title)
                .font(theme::semibold(24.0))
                .color(theme::TEXT),
        );
        ui.add_space(20.0);

        egui::Frame::new()
            .fill(theme::SURFACE)
            .corner_radius(CornerRadius::same(theme::RADIUS_LG))
            .inner_margin(Margin::symmetric(32, 28))
            .show(ui, |ui| {
                ui.set_width(420.0);
                ui.vertical_centered(|ui| match &state {
                    LoginUiState::Idle => {}
                    LoginUiState::Requesting => {
                        spinner_row(ui, s.common_loading);
                        ui.add_space(18.0);
                        if ui.add(secondary_button(s.login_cancel)).clicked() {
                            app.api.cancel_login();
                            // Failed with an empty detail renders the localized
                            // "cancelled" message and keeps auto-start from
                            // immediately restarting the flow.
                            app.login = LoginUiState::Failed(String::new());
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
                        if ui.add(primary_button(s.login_open_browser)).clicked()
                            && let Err(err) = open::that(url)
                        {
                            tracing::warn!("no se pudo abrir el navegador: {err}");
                        }
                        ui.add_space(18.0);
                        spinner_row(ui, s.login_waiting);
                        ui.add_space(18.0);
                        if ui.add(secondary_button(s.login_cancel)).clicked() {
                            app.api.cancel_login();
                            app.login = LoginUiState::Failed(String::new());
                        }
                    }
                    LoginUiState::Expired(_) | LoginUiState::Failed(_) => {
                        let message = status_message(&state, s).unwrap_or_default().to_owned();
                        ui.label(
                            RichText::new(message)
                                .font(theme::regular(15.0))
                                .color(theme::ERROR),
                        );
                        ui.add_space(18.0);
                        if ui.add(primary_button(s.login_retry)).clicked() {
                            app.login = LoginUiState::Requesting;
                            app.api.start_login();
                        }
                    }
                });
            });
    });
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

fn primary_button(label: &str) -> egui::Button<'static> {
    egui::Button::new(
        RichText::new(label.to_owned())
            .font(theme::semibold(14.0))
            .color(theme::BG),
    )
    .fill(theme::ACCENT)
    .corner_radius(CornerRadius::same(theme::RADIUS_SM))
    .min_size(Vec2::new(220.0, 38.0))
}

fn secondary_button(label: &str) -> egui::Button<'static> {
    egui::Button::new(
        RichText::new(label.to_owned())
            .font(theme::regular(14.0))
            .color(theme::TEXT),
    )
    .fill(theme::SURFACE_ELEVATED)
    .corner_radius(CornerRadius::same(theme::RADIUS_SM))
    .min_size(Vec2::new(160.0, 36.0))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::i18n::{Language, strings};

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
}
