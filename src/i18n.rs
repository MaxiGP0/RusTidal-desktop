//! Bilingual UI copy (Spanish / English) and language resolution.
//!
//! Every user-facing string lives in the typed [`Strings`] struct, with one fully
//! populated table per language ([`STRINGS_ES`], [`STRINGS_EN`]). The compiler
//! enforces that both tables define every field.

use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Language {
    Es,
    En,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum LanguagePref {
    #[default]
    System,
    Es,
    En,
}

pub struct Strings {
    pub app_name: &'static str,
    pub nav_home: &'static str,
    pub nav_search: &'static str,
    pub nav_library: &'static str,
    pub nav_playlists: &'static str,
    pub nav_downloads: &'static str,
    pub nav_settings: &'static str,
    pub login_title: &'static str,
    pub login_open_browser: &'static str,
    pub login_waiting: &'static str,
    pub login_cancel: &'static str,
    pub login_expired: &'static str,
    pub login_retry: &'static str,
    pub login_cancelled: &'static str,
    pub login_denied: &'static str,
    pub login_cancelling: &'static str,
    pub login_saving: &'static str,
    pub login_save_failed: &'static str,
    pub login_incomplete: &'static str,
    pub login_invalid_lifetime: &'static str,
    pub login_worker_unavailable: &'static str,
    pub login_reconnect_failed: &'static str,
    pub storage_save_failed: &'static str,
    pub storage_clear_failed: &'static str,
    pub back: &'static str,
    pub view_album: &'static str,
    pub settings_title: &'static str,
    pub settings_language: &'static str,
    pub language_system: &'static str,
    pub language_es: &'static str,
    pub language_en: &'static str,
    pub common_loading: &'static str,
    pub common_retry: &'static str,
    pub common_cancel: &'static str,
    pub offline_banner: &'static str,
    pub mpv_missing_title: &'static str,
    pub mpv_missing_body: &'static str,
    pub toast_added_to_queue: &'static str,
    pub toast_error: &'static str,
    pub play: &'static str,
    pub pause: &'static str,
    pub previous: &'static str,
    pub next: &'static str,
    pub shuffle: &'static str,
    pub repeat: &'static str,
    pub repeat_off: &'static str,
    pub repeat_queue: &'static str,
    pub repeat_track: &'static str,
    pub mute: &'static str,
    pub queue: &'static str,
    pub lyrics: &'static str,
    pub now_playing_empty: &'static str,
    pub quality_flac: &'static str,
    pub quality_aac: &'static str,
    pub playback_error: &'static str,
    pub stream_error: &'static str,
    pub library_tracks: &'static str,
    pub library_albums: &'static str,
    pub library_artists: &'static str,
    pub library_playlists: &'static str,
    pub sort_label: &'static str,
    pub sort_alpha: &'static str,
    pub sort_date: &'static str,
    pub sort_artist: &'static str,
    pub tab_yours: &'static str,
    pub tab_saved: &'static str,
    pub tab_tidal: &'static str,
    pub empty_library: &'static str,
    pub library_load_failed: &'static str,
    pub library_state_unconfirmed: &'static str,
    pub library_favorite_unconfirmed: &'static str,
    pub toast_favorite_failed: &'static str,
    pub toast_follow_failed: &'static str,
    pub quality_max_tooltip: &'static str,
    pub quality_hifi_tooltip: &'static str,
    pub favorite_add: &'static str,
    pub favorite_remove: &'static str,
    pub more_actions: &'static str,
    pub library_track_count: &'static str,
    pub search_placeholder: &'static str,
    pub search_hint: &'static str,
    pub search_no_results: &'static str,
    pub search_tab_with_count: &'static str,
    pub load_more: &'static str,
    pub search_clear: &'static str,
    pub search_load_failed: &'static str,
    pub search_playlist_ownership_failed: &'static str,
}

/// Resolves the UI language: an explicit preference always wins; `System`
/// follows the OS locale (`es*`, case-insensitive, maps to Spanish; anything
/// else, including a missing locale, falls back to English).
pub fn resolve_language(pref: LanguagePref, system_locale: Option<&str>) -> Language {
    match pref {
        LanguagePref::Es => Language::Es,
        LanguagePref::En => Language::En,
        LanguagePref::System => match system_locale {
            Some(locale) if locale.trim().to_ascii_lowercase().starts_with("es") => Language::Es,
            _ => Language::En,
        },
    }
}

/// Returns the complete string table for `lang`.
pub fn strings(lang: Language) -> &'static Strings {
    match lang {
        Language::Es => &STRINGS_ES,
        Language::En => &STRINGS_EN,
    }
}

pub static STRINGS_ES: Strings = Strings {
    app_name: "Tidal Desktop",
    nav_home: "Inicio",
    nav_search: "Buscar",
    nav_library: "Biblioteca",
    nav_playlists: "Playlists",
    nav_downloads: "Descargas",
    nav_settings: "Ajustes",
    login_title: "Inicia sesión con tu cuenta de Tidal",
    login_open_browser: "Abrir en navegador",
    login_waiting: "Esperando autorización…",
    login_cancel: "Cancelar",
    login_expired: "El código expiró. Vuelve a intentarlo.",
    login_retry: "Reintentar",
    login_cancelled: "Inicio de sesión cancelado.",
    login_denied: "Se denegó el acceso a tu cuenta.",
    login_cancelling: "Cancelando…",
    login_saving: "Guardando sesión…",
    login_save_failed: "No se pudo guardar la sesión. Vuelve a intentarlo.",
    login_incomplete: "Tidal no devolvió una sesión completa. Vuelve a intentarlo.",
    login_invalid_lifetime: "La duración del código de dispositivo no es válida. Vuelve a intentarlo.",
    login_worker_unavailable: "El servicio de red no está disponible. Vuelve a intentarlo.",
    login_reconnect_failed: "Se perdió la conexión con el servicio de red. Vuelve a intentarlo.",
    storage_save_failed: "No se pudo guardar la configuración. Reintentar.",
    storage_clear_failed: "No se pudo limpiar la sesión en disco. Reintentar.",
    back: "Volver",
    view_album: "Álbum",
    settings_title: "Ajustes",
    settings_language: "Idioma",
    language_system: "Sistema",
    language_es: "Español",
    language_en: "Inglés",
    common_loading: "Cargando…",
    common_retry: "Reintentar",
    common_cancel: "Cancelar",
    offline_banner: "Sin conexión",
    mpv_missing_title: "No se encontró mpv",
    mpv_missing_body: "Tidal Desktop necesita mpv para reproducir audio. Ejecuta scripts\\fetch-mpv.ps1 o instala mpv y vuelve a intentarlo.",
    toast_added_to_queue: "Añadido a la cola",
    toast_error: "Algo salió mal",
    play: "Reproducir",
    pause: "Pausar",
    previous: "Anterior",
    next: "Siguiente",
    shuffle: "Aleatorio",
    repeat: "Repetir",
    repeat_off: "Repetición desactivada",
    repeat_queue: "Repetir cola",
    repeat_track: "Repetir pista",
    mute: "Silenciar",
    queue: "Cola",
    lyrics: "Letras",
    now_playing_empty: "Nada en reproducción",
    quality_flac: "FLAC {bit_depth}-bit · {khz} kHz",
    quality_aac: "AAC {kbps}",
    playback_error: "Error de reproducción",
    stream_error: "No se pudo obtener el audio de esta pista",
    library_tracks: "Pistas",
    library_albums: "Álbumes",
    library_artists: "Artistas",
    library_playlists: "Playlists",
    sort_label: "Ordenar",
    sort_alpha: "A–Z",
    sort_date: "Recientes",
    sort_artist: "Por artista",
    tab_yours: "Tuyas",
    tab_saved: "Guardadas",
    tab_tidal: "De Tidal",
    empty_library: "Todavía no hay nada en tu biblioteca.",
    library_load_failed: "No se pudo cargar la biblioteca.",
    library_state_unconfirmed: "No se pudo confirmar el estado de tus favoritos.",
    library_favorite_unconfirmed: "No se pudo confirmar este favorito tras varios intentos.",
    toast_favorite_failed: "No se pudo actualizar el favorito.",
    toast_follow_failed: "No se pudo actualizar el artista seguido.",
    quality_max_tooltip: "Calidad máxima (HiRes Lossless)",
    quality_hifi_tooltip: "Calidad Hi-Fi (Lossless)",
    favorite_add: "Agregar a favoritos",
    favorite_remove: "Quitar de favoritos",
    more_actions: "Más opciones",
    library_track_count: "{count} pistas",
    search_placeholder: "Buscar pistas, álbumes, artistas o playlists…",
    search_hint: "Escribe al menos 2 caracteres para buscar.",
    search_no_results: "No se encontraron resultados.",
    search_tab_with_count: "{tab} ({count})",
    load_more: "Cargar más",
    search_clear: "Limpiar búsqueda",
    search_load_failed: "No se pudieron cargar los resultados de búsqueda.",
    search_playlist_ownership_failed: "No se pudo verificar la propiedad de las playlists.",
};

pub static STRINGS_EN: Strings = Strings {
    app_name: "Tidal Desktop",
    nav_home: "Home",
    nav_search: "Search",
    nav_library: "Library",
    nav_playlists: "Playlists",
    nav_downloads: "Downloads",
    nav_settings: "Settings",
    login_title: "Sign in with your Tidal account",
    login_open_browser: "Open in browser",
    login_waiting: "Waiting for authorization…",
    login_cancel: "Cancel",
    login_expired: "The code expired. Please try again.",
    login_retry: "Retry",
    login_cancelled: "Sign-in cancelled.",
    login_denied: "Access to your account was denied.",
    login_cancelling: "Cancelling…",
    login_saving: "Saving session…",
    login_save_failed: "Could not save the session. Please try again.",
    login_incomplete: "Tidal did not return a complete session. Please try again.",
    login_invalid_lifetime: "The device code lifetime is invalid. Please try again.",
    login_worker_unavailable: "The network worker is unavailable. Please try again.",
    login_reconnect_failed: "Lost connection to the network worker. Please try again.",
    storage_save_failed: "Could not save the configuration. Retry.",
    storage_clear_failed: "Could not clear the session on disk. Retry.",
    back: "Back",
    view_album: "Album",
    settings_title: "Settings",
    settings_language: "Language",
    language_system: "System",
    language_es: "Spanish",
    language_en: "English",
    common_loading: "Loading…",
    common_retry: "Retry",
    common_cancel: "Cancel",
    offline_banner: "You're offline",
    mpv_missing_title: "mpv was not found",
    mpv_missing_body: "Tidal Desktop needs mpv to play audio. Run scripts\\fetch-mpv.ps1 or install mpv and try again.",
    toast_added_to_queue: "Added to queue",
    toast_error: "Something went wrong",
    play: "Play",
    pause: "Pause",
    previous: "Previous",
    next: "Next",
    shuffle: "Shuffle",
    repeat: "Repeat",
    repeat_off: "Repeat off",
    repeat_queue: "Repeat queue",
    repeat_track: "Repeat track",
    mute: "Mute",
    queue: "Queue",
    lyrics: "Lyrics",
    now_playing_empty: "Nothing playing",
    quality_flac: "FLAC {bit_depth}-bit · {khz} kHz",
    quality_aac: "AAC {kbps}",
    playback_error: "Playback error",
    stream_error: "Could not get the audio stream for this track",
    library_tracks: "Tracks",
    library_albums: "Albums",
    library_artists: "Artists",
    library_playlists: "Playlists",
    sort_label: "Sort",
    sort_alpha: "A–Z",
    sort_date: "Recent",
    sort_artist: "By artist",
    tab_yours: "Yours",
    tab_saved: "Saved",
    tab_tidal: "From Tidal",
    empty_library: "Nothing in your library yet.",
    library_load_failed: "Could not load your library.",
    library_state_unconfirmed: "Your favorites state could not be confirmed.",
    library_favorite_unconfirmed: "This favorite could not be confirmed after several attempts.",
    toast_favorite_failed: "Could not update the favorite.",
    toast_follow_failed: "Could not update the followed artist.",
    quality_max_tooltip: "Max quality (HiRes Lossless)",
    quality_hifi_tooltip: "Hi-Fi quality (Lossless)",
    favorite_add: "Add to favorites",
    favorite_remove: "Remove from favorites",
    more_actions: "More options",
    library_track_count: "{count} tracks",
    search_placeholder: "Search tracks, albums, artists or playlists…",
    search_hint: "Type at least 2 characters to search.",
    search_no_results: "No results found.",
    search_tab_with_count: "{tab} ({count})",
    load_more: "Load more",
    search_clear: "Clear search",
    search_load_failed: "Could not load search results.",
    search_playlist_ownership_failed: "Could not verify playlist ownership.",
};

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    #[test]
    fn resolves_pref_and_system_locale() {
        assert_eq!(
            resolve_language(LanguagePref::System, Some("es-AR")),
            Language::Es
        );
        assert_eq!(
            resolve_language(LanguagePref::System, Some("en-US")),
            Language::En
        );
        assert_eq!(
            resolve_language(LanguagePref::System, Some("fr-FR")),
            Language::En
        );
        assert_eq!(resolve_language(LanguagePref::System, None), Language::En);
        assert_eq!(
            resolve_language(LanguagePref::Es, Some("en-US")),
            Language::Es
        );
        assert_eq!(
            resolve_language(LanguagePref::En, Some("es-ES")),
            Language::En
        );
    }

    /// Exhaustively destructures `Strings` (no `..`) so that adding a new UI key
    /// without covering it here is a compile error.
    fn field_values(s: &Strings) -> BTreeMap<&'static str, &'static str> {
        let Strings {
            app_name,
            nav_home,
            nav_search,
            nav_library,
            nav_playlists,
            nav_downloads,
            nav_settings,
            login_title,
            login_open_browser,
            login_waiting,
            login_cancel,
            login_expired,
            login_retry,
            login_cancelled,
            login_denied,
            login_cancelling,
            login_saving,
            login_save_failed,
            login_incomplete,
            login_invalid_lifetime,
            login_worker_unavailable,
            login_reconnect_failed,
            storage_save_failed,
            storage_clear_failed,
            back,
            view_album,
            settings_title,
            settings_language,
            language_system,
            language_es,
            language_en,
            common_loading,
            common_retry,
            common_cancel,
            offline_banner,
            mpv_missing_title,
            mpv_missing_body,
            toast_added_to_queue,
            toast_error,
            play,
            pause,
            previous,
            next,
            shuffle,
            repeat,
            repeat_off,
            repeat_queue,
            repeat_track,
            mute,
            queue,
            lyrics,
            now_playing_empty,
            quality_flac,
            quality_aac,
            playback_error,
            stream_error,
            library_tracks,
            library_albums,
            library_artists,
            library_playlists,
            sort_label,
            sort_alpha,
            sort_date,
            sort_artist,
            tab_yours,
            tab_saved,
            tab_tidal,
            empty_library,
            library_load_failed,
            library_state_unconfirmed,
            library_favorite_unconfirmed,
            toast_favorite_failed,
            toast_follow_failed,
            quality_max_tooltip,
            quality_hifi_tooltip,
            favorite_add,
            favorite_remove,
            more_actions,
            library_track_count,
            search_placeholder,
            search_hint,
            search_no_results,
            search_tab_with_count,
            load_more,
            search_clear,
            search_load_failed,
            search_playlist_ownership_failed,
        } = *s;
        BTreeMap::from([
            ("app_name", app_name),
            ("nav_home", nav_home),
            ("nav_search", nav_search),
            ("nav_library", nav_library),
            ("nav_playlists", nav_playlists),
            ("nav_downloads", nav_downloads),
            ("nav_settings", nav_settings),
            ("login_title", login_title),
            ("login_open_browser", login_open_browser),
            ("login_waiting", login_waiting),
            ("login_cancel", login_cancel),
            ("login_expired", login_expired),
            ("login_retry", login_retry),
            ("login_cancelled", login_cancelled),
            ("login_denied", login_denied),
            ("login_cancelling", login_cancelling),
            ("login_saving", login_saving),
            ("login_save_failed", login_save_failed),
            ("login_incomplete", login_incomplete),
            ("login_invalid_lifetime", login_invalid_lifetime),
            ("login_worker_unavailable", login_worker_unavailable),
            ("login_reconnect_failed", login_reconnect_failed),
            ("storage_save_failed", storage_save_failed),
            ("storage_clear_failed", storage_clear_failed),
            ("back", back),
            ("view_album", view_album),
            ("settings_title", settings_title),
            ("settings_language", settings_language),
            ("language_system", language_system),
            ("language_es", language_es),
            ("language_en", language_en),
            ("common_loading", common_loading),
            ("common_retry", common_retry),
            ("common_cancel", common_cancel),
            ("offline_banner", offline_banner),
            ("mpv_missing_title", mpv_missing_title),
            ("mpv_missing_body", mpv_missing_body),
            ("toast_added_to_queue", toast_added_to_queue),
            ("toast_error", toast_error),
            ("play", play),
            ("pause", pause),
            ("previous", previous),
            ("next", next),
            ("shuffle", shuffle),
            ("repeat", repeat),
            ("repeat_off", repeat_off),
            ("repeat_queue", repeat_queue),
            ("repeat_track", repeat_track),
            ("mute", mute),
            ("queue", queue),
            ("lyrics", lyrics),
            ("now_playing_empty", now_playing_empty),
            ("quality_flac", quality_flac),
            ("quality_aac", quality_aac),
            ("playback_error", playback_error),
            ("stream_error", stream_error),
            ("library_tracks", library_tracks),
            ("library_albums", library_albums),
            ("library_artists", library_artists),
            ("library_playlists", library_playlists),
            ("sort_label", sort_label),
            ("sort_alpha", sort_alpha),
            ("sort_date", sort_date),
            ("sort_artist", sort_artist),
            ("tab_yours", tab_yours),
            ("tab_saved", tab_saved),
            ("tab_tidal", tab_tidal),
            ("empty_library", empty_library),
            ("library_load_failed", library_load_failed),
            ("library_state_unconfirmed", library_state_unconfirmed),
            ("library_favorite_unconfirmed", library_favorite_unconfirmed),
            ("toast_favorite_failed", toast_favorite_failed),
            ("toast_follow_failed", toast_follow_failed),
            ("quality_max_tooltip", quality_max_tooltip),
            ("quality_hifi_tooltip", quality_hifi_tooltip),
            ("favorite_add", favorite_add),
            ("favorite_remove", favorite_remove),
            ("more_actions", more_actions),
            ("library_track_count", library_track_count),
            ("search_placeholder", search_placeholder),
            ("search_hint", search_hint),
            ("search_no_results", search_no_results),
            ("search_tab_with_count", search_tab_with_count),
            ("load_more", load_more),
            ("search_clear", search_clear),
            ("search_load_failed", search_load_failed),
            (
                "search_playlist_ownership_failed",
                search_playlist_ownership_failed,
            ),
        ])
    }

    #[test]
    fn both_languages_are_complete_and_distinct() {
        let es = field_values(strings(Language::Es));
        let en = field_values(strings(Language::En));
        assert_eq!(es.len(), 87, "Strings table is missing fields in the test");
        assert_eq!(es.len(), en.len());

        for (lang, table) in [(Language::Es, &es), (Language::En, &en)] {
            for (field, value) in table {
                assert!(
                    !value.trim().is_empty(),
                    "{lang:?} string `{field}` must not be empty"
                );
            }
        }

        assert_eq!(strings(Language::Es).app_name, "Tidal Desktop");
        assert_eq!(strings(Language::En).app_name, "Tidal Desktop");

        // Proper nouns / loanwords and technical unit formats shared verbatim
        // by both locales.
        let shared = [
            "app_name",
            "nav_playlists",
            "quality_flac",
            "quality_aac",
            "library_playlists",
            "sort_alpha",
            "search_tab_with_count",
        ];
        for (field, es_value) in &es {
            if shared.contains(field) {
                assert_eq!(
                    es_value, &en[*field],
                    "`{field}` is expected to be identical in both languages"
                );
            } else {
                assert_ne!(
                    es_value, &en[*field],
                    "`{field}` must be translated in Es and En"
                );
            }
        }

        // Representative fields with their expected copy.
        assert_eq!(es["nav_home"], "Inicio");
        assert_eq!(en["nav_home"], "Home");
        assert_eq!(es["nav_search"], "Buscar");
        assert_eq!(en["nav_search"], "Search");
        assert_eq!(es["settings_title"], "Ajustes");
        assert_eq!(en["settings_title"], "Settings");
        assert_eq!(es["offline_banner"], "Sin conexión");
        assert_eq!(en["offline_banner"], "You're offline");
        assert!(
            es["login_reconnect_failed"].contains("conexión")
                && en["login_reconnect_failed"].contains("connection")
        );
    }

    #[test]
    fn language_pref_serializes_lowercase_and_defaults_to_system() {
        assert_eq!(LanguagePref::default(), LanguagePref::System);
        assert_eq!(
            serde_json::to_string(&LanguagePref::System).unwrap(),
            "\"system\""
        );
        assert_eq!(serde_json::to_string(&LanguagePref::Es).unwrap(), "\"es\"");
        assert_eq!(serde_json::to_string(&LanguagePref::En).unwrap(), "\"en\"");
        assert_eq!(
            serde_json::from_str::<LanguagePref>("\"es\"").unwrap(),
            LanguagePref::Es
        );
        assert_eq!(serde_json::to_string(&Language::Es).unwrap(), "\"es\"");
        assert_eq!(serde_json::to_string(&Language::En).unwrap(), "\"en\"");
    }
}
