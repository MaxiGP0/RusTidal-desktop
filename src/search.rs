//! Search view state and debounce helpers.
//!
//! Pure, UI-independent state containers for the Search view: the debounce
//! rule, per-tab pagination bookkeeping and the whole-view search state.

use std::time::{Duration, Instant};

use crate::api::{Album, Artist, Playlist, SearchKind, SearchPage, Track};

/// Quiet period after the last edit before a typed query is searched.
pub const SEARCH_DEBOUNCE_MS: u64 = 350;
/// Minimum trimmed query length (in characters) required to search.
pub const SEARCH_MIN_CHARS: usize = 2;
/// Deterministic display order of the search result tabs.
pub const SEARCH_TABS: [SearchKind; 4] = [
    SearchKind::Tracks,
    SearchKind::Albums,
    SearchKind::Artists,
    SearchKind::Playlists,
];

/// Decides whether a debounced search should fire for `query`.
///
/// Returns `Some(trimmed)` when the trimmed query has at least
/// [`SEARCH_MIN_CHARS`] characters, the last edit is at least
/// [`SEARCH_DEBOUNCE_MS`] old (`last_edit + 350ms <= now`), and the trimmed
/// query differs from `already_searched`. Returns `None` otherwise (including
/// when `last_edit` is `None`).
pub fn debounce_due(
    query: &str,
    last_edit: Option<Instant>,
    now: Instant,
    already_searched: Option<&str>,
) -> Option<String> {
    let trimmed = query.trim();
    if trimmed.chars().count() < SEARCH_MIN_CHARS {
        return None;
    }
    let last_edit = last_edit?;
    if now.saturating_duration_since(last_edit) < Duration::from_millis(SEARCH_DEBOUNCE_MS) {
        return None;
    }
    if already_searched.map(str::trim) == Some(trimmed) {
        return None;
    }
    Some(trimmed.to_owned())
}

/// Per-tab results and pagination bookkeeping.
#[derive(Clone, Debug)]
pub struct TabState<T> {
    pub items: Vec<T>,
    pub next: Option<String>,
    pub total: Option<u32>,
    pub loading: bool,
    pub error: Option<String>,
    pub loaded: bool,
}

impl<T> Default for TabState<T> {
    fn default() -> Self {
        Self {
            items: Vec::new(),
            next: None,
            total: None,
            loading: false,
            error: None,
            loaded: false,
        }
    }
}

impl<T> TabState<T> {
    /// Applies a fetched page. Replacing sets `total` (even to `None`);
    /// appending extends `items` and keeps the previous `total` when the
    /// continuation page omits it.
    pub fn apply_page(&mut self, page: SearchPage<T>, append: bool) {
        if append {
            self.items.extend(page.items);
            if page.total.is_some() {
                self.total = page.total;
            }
        } else {
            self.items = page.items;
            self.total = page.total;
        }
        self.next = page.next;
        self.loading = false;
        self.error = None;
        self.loaded = true;
    }
}

/// Whole-view search state: query text, active tab and per-tab results.
#[derive(Debug)]
pub struct SearchState {
    pub query: String,
    pub tab: SearchKind,
    pub focused: bool,
    pub last_edit: Option<Instant>,
    pub last_searched: Option<String>,
    pub tracks: TabState<Track>,
    pub albums: TabState<Album>,
    pub artists: TabState<Artist>,
    pub playlists: TabState<Playlist>,
}

impl Default for SearchState {
    fn default() -> Self {
        Self {
            query: String::new(),
            tab: SearchKind::Tracks,
            focused: false,
            last_edit: None,
            last_searched: None,
            tracks: TabState::default(),
            albums: TabState::default(),
            artists: TabState::default(),
            playlists: TabState::default(),
        }
    }
}

impl SearchState {
    /// Records a text edit: updates the query, keeps the field focused and
    /// marks the debounce clock at `now`.
    pub fn on_text_changed(&mut self, text: String, now: Instant) {
        self.query = text;
        self.focused = true;
        self.last_edit = Some(now);
    }

    /// Immediate submit (Enter): returns the trimmed query when it has at
    /// least [`SEARCH_MIN_CHARS`] characters, refreshes `last_searched` and
    /// resets `last_edit`. Short queries return `None` without touching state.
    pub fn submit_now(&mut self) -> Option<String> {
        let trimmed = self.query.trim();
        if trimmed.chars().count() < SEARCH_MIN_CHARS {
            return None;
        }
        let query = trimmed.to_owned();
        self.last_searched = Some(query.clone());
        self.last_edit = None;
        Some(query)
    }

    /// Debounced search candidate at `now`, using the current query,
    /// `last_edit` and `last_searched`.
    pub fn pending_debounce(&self, now: Instant) -> Option<String> {
        debounce_due(
            &self.query,
            self.last_edit,
            now,
            self.last_searched.as_deref(),
        )
    }

    /// Clears results for every tab and forgets `last_searched` so the same
    /// query can be searched again; keeps the typed query, active tab, focus
    /// flag and edit timestamp.
    pub fn clear_results(&mut self) {
        self.last_searched = None;
        self.tracks = TabState::default();
        self.albums = TabState::default();
        self.artists = TabState::default();
        self.playlists = TabState::default();
    }

    /// Time left until the pending debounce is due, if a search is waiting.
    pub fn debounce_remaining(&self, now: Instant) -> Option<Duration> {
        let trimmed = self.query.trim();
        if trimmed.chars().count() < SEARCH_MIN_CHARS {
            return None;
        }
        if self.last_searched.as_deref().map(str::trim) == Some(trimmed) {
            return None;
        }
        let last_edit = self.last_edit?;
        let due = last_edit + Duration::from_millis(SEARCH_DEBOUNCE_MS);
        Some(due.saturating_duration_since(now))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::{Album, Artist, Playlist, SearchKind, SearchPage, Track};
    use std::time::{Duration, Instant};

    fn sample_track(id: u64) -> Track {
        Track {
            id,
            title: format!("Track {id}"),
            ..Track::default()
        }
    }

    fn sample_album(id: u64) -> Album {
        Album {
            id,
            title: format!("Album {id}"),
            ..Album::default()
        }
    }

    fn sample_artist(id: u64) -> Artist {
        Artist {
            id,
            name: format!("Artist {id}"),
            ..Artist::default()
        }
    }

    fn sample_playlist(uuid: &str) -> Playlist {
        Playlist {
            uuid: uuid.to_owned(),
            title: format!("Playlist {uuid}"),
            ..Playlist::default()
        }
    }

    fn tab_is_default<T>(tab: &TabState<T>) {
        assert!(tab.items.is_empty(), "items must be empty");
        assert_eq!(tab.next, None);
        assert_eq!(tab.total, None);
        assert!(!tab.loading);
        assert_eq!(tab.error, None);
        assert!(!tab.loaded);
    }

    #[test]
    fn debounce_waits_350ms_and_requires_two_chars() {
        let t0 = Instant::now();
        assert_eq!(
            debounce_due("d", Some(t0), t0 + Duration::from_millis(1000), None),
            None,
            "one character must not search"
        );
        assert_eq!(
            debounce_due("  d  ", Some(t0), t0 + Duration::from_millis(1000), None),
            None,
            "trimmed length governs the minimum"
        );
        assert_eq!(
            debounce_due("da", Some(t0), t0 + Duration::from_millis(349), None),
            None,
            "must wait the full debounce window"
        );
        assert_eq!(
            debounce_due("da", Some(t0), t0 + Duration::from_millis(350), None),
            Some("da".to_owned()),
            "350ms exactly is due"
        );
        assert_eq!(
            debounce_due(
                "  daft punk  ",
                Some(t0),
                t0 + Duration::from_millis(500),
                None
            ),
            Some("daft punk".to_owned()),
            "returned query is trimmed"
        );
    }

    #[test]
    fn debounce_ignores_unchanged_query() {
        let t0 = Instant::now();
        let later = t0 + Duration::from_millis(1000);
        assert_eq!(
            debounce_due("daft punk", Some(t0), later, Some("daft punk")),
            None,
            "same trimmed query already searched must not re-fire"
        );
        assert_eq!(
            debounce_due("  daft punk ", Some(t0), later, Some("daft punk")),
            None,
            "comparison is against the trimmed query"
        );
        assert_eq!(
            debounce_due("daft punk live", Some(t0), later, Some("daft punk")),
            Some("daft punk live".to_owned()),
            "changed query fires"
        );
        assert_eq!(
            debounce_due("daft punk", Some(t0), later, Some("other")),
            Some("daft punk".to_owned()),
            "different last search fires"
        );
    }

    #[test]
    fn debounce_handles_whitespace_missing_edit_and_unicode() {
        let t0 = Instant::now();
        let later = t0 + Duration::from_secs(1);
        assert_eq!(debounce_due("daft", None, later, None), None);
        assert_eq!(debounce_due("   ", Some(t0), later, None), None);
        assert_eq!(debounce_due(" a ", Some(t0), later, None), None);
        assert_eq!(
            debounce_due("é", Some(t0), later, None),
            None,
            "minimum length counts characters, not UTF-8 bytes"
        );
        assert_eq!(
            debounce_due("éé", Some(t0), later, None),
            Some("éé".to_owned())
        );
        assert_eq!(
            debounce_due(
                "daft",
                Some(t0),
                t0 + Duration::from_millis(350) - Duration::from_nanos(1),
                None
            ),
            None,
            "one nanosecond before the deadline is not due"
        );
        assert_eq!(
            debounce_due("daft", Some(t0), t0, None),
            None,
            "a clock earlier than the edit is not due"
        );
    }

    #[test]
    fn submit_now_trims_and_updates_state() {
        let mut state = SearchState::default();
        let t0 = Instant::now();
        state.on_text_changed("  daft punk  ".into(), t0);
        assert_eq!(state.query, "  daft punk  ");
        assert!(state.focused);
        assert_eq!(state.last_edit, Some(t0));

        assert_eq!(state.submit_now(), Some("daft punk".to_owned()));
        assert_eq!(state.last_searched.as_deref(), Some("daft punk"));
        assert_eq!(state.last_edit, None, "submit resets the debounce clock");
        assert_eq!(state.query, "  daft punk  ", "typed text is preserved");

        state.query = " a ".into();
        assert_eq!(state.submit_now(), None);
        assert_eq!(
            state.last_searched.as_deref(),
            Some("daft punk"),
            "a too-short submit leaves the previous search intact"
        );

        state.query = "   ".into();
        assert_eq!(state.submit_now(), None);
    }

    #[test]
    fn clear_results_resets_tabs() {
        let mut state = SearchState::default();
        let t0 = Instant::now();
        state.query = "daft".into();
        state.tab = SearchKind::Albums;
        state.focused = true;
        state.last_edit = Some(t0);
        state.last_searched = Some("daft".into());
        state.tracks = TabState {
            items: vec![sample_track(1)],
            next: Some("cursor".into()),
            total: Some(10),
            loading: true,
            error: Some("boom".into()),
            loaded: true,
        };
        state.albums = TabState {
            items: vec![sample_album(2)],
            next: Some("cursor".into()),
            total: Some(4),
            loading: false,
            error: None,
            loaded: true,
        };
        state.artists = TabState {
            items: vec![sample_artist(3)],
            next: None,
            total: Some(1),
            loading: false,
            error: Some("err".into()),
            loaded: false,
        };
        state.playlists = TabState {
            items: vec![sample_playlist("pl")],
            next: Some("next".into()),
            total: None,
            loading: true,
            error: None,
            loaded: true,
        };

        state.clear_results();

        tab_is_default(&state.tracks);
        tab_is_default(&state.albums);
        tab_is_default(&state.artists);
        tab_is_default(&state.playlists);
        assert_eq!(state.last_searched, None, "last search is forgotten");
        assert_eq!(state.query, "daft", "typed text is kept");
        assert_eq!(state.tab, SearchKind::Albums, "active tab is kept");
        assert!(state.focused, "focus flag is kept");
        assert_eq!(state.last_edit, Some(t0), "edit timestamp is kept");
        assert_eq!(
            state.pending_debounce(t0 + Duration::from_secs(1)),
            Some("daft".to_owned()),
            "clearing results makes the same query searchable again"
        );
    }

    #[test]
    fn tab_state_default_apply_and_total_bookkeeping() {
        let mut tab: TabState<Track> = TabState::default();
        tab_is_default(&tab);

        tab.loading = true;
        tab.error = Some("old".into());
        tab.apply_page(
            SearchPage {
                items: vec![sample_track(1), sample_track(2)],
                next: Some("cursor-2".into()),
                total: Some(5),
            },
            false,
        );
        assert_eq!(tab.items.len(), 2);
        assert_eq!(tab.next.as_deref(), Some("cursor-2"));
        assert_eq!(tab.total, Some(5));
        assert!(tab.loaded && !tab.loading);
        assert_eq!(tab.error, None);

        // Continuation page without `total` preserves the known total.
        tab.loading = true;
        tab.apply_page(
            SearchPage {
                items: vec![sample_track(3)],
                next: Some("cursor-3".into()),
                total: None,
            },
            true,
        );
        let ids: Vec<u64> = tab.items.iter().map(|track| track.id).collect();
        assert_eq!(ids, vec![1, 2, 3], "append keeps previous items in order");
        assert_eq!(tab.total, Some(5), "append preserves known total");
        assert_eq!(tab.next.as_deref(), Some("cursor-3"));

        // Continuation page with total refreshes it.
        tab.apply_page(
            SearchPage {
                items: vec![sample_track(4)],
                next: None,
                total: Some(6),
            },
            true,
        );
        assert_eq!(tab.total, Some(6));
        assert_eq!(tab.next, None);

        // Fresh replace clears stale total when the API omits it.
        tab.apply_page(
            SearchPage {
                items: vec![sample_track(9)],
                next: None,
                total: None,
            },
            false,
        );
        assert_eq!(tab.total, None);
        assert_eq!(tab.items.len(), 1);
        assert_eq!(tab.items[0].id, 9);
    }

    #[test]
    fn search_state_default_on_text_changed_and_pending_debounce() {
        let mut state = SearchState::default();
        assert_eq!(state.query, "");
        assert_eq!(state.tab, SearchKind::Tracks);
        assert!(!state.focused);
        assert_eq!(state.last_edit, None);
        assert_eq!(state.last_searched, None);
        tab_is_default(&state.tracks);
        tab_is_default(&state.albums);
        tab_is_default(&state.artists);
        tab_is_default(&state.playlists);

        let t0 = Instant::now();
        state.on_text_changed("  daft  ".into(), t0);
        assert_eq!(state.query, "  daft  ");
        assert!(state.focused);
        assert_eq!(state.last_edit, Some(t0));
        assert_eq!(
            state.pending_debounce(t0 + Duration::from_millis(349)),
            None
        );
        assert_eq!(
            state.debounce_remaining(t0),
            Some(Duration::from_millis(350))
        );
        assert_eq!(
            state.debounce_remaining(t0 + Duration::from_millis(100)),
            Some(Duration::from_millis(250))
        );
        assert_eq!(
            state.pending_debounce(t0 + Duration::from_millis(350)),
            Some("daft".to_owned())
        );

        // After a search starts (last_searched set, last_edit cleared) the
        // same query must not re-fire and nothing is pending.
        state.last_searched = Some("daft".into());
        state.last_edit = None;
        assert_eq!(state.pending_debounce(t0 + Duration::from_secs(1)), None);
        assert_eq!(state.debounce_remaining(t0 + Duration::from_secs(1)), None);

        // A short query is never due and schedules no wakeup.
        state.query = " d ".into();
        state.last_searched = None;
        state.last_edit = Some(t0);
        assert_eq!(state.pending_debounce(t0 + Duration::from_secs(1)), None);
        assert_eq!(state.debounce_remaining(t0 + Duration::from_secs(1)), None);
    }
}
