//! Pure sorting helpers for the Library view.
//!
//! Every helper re-orders the slice in place using only public model fields so
//! the UI can sort clones of each collection per frame and tests can cover the
//! ordering rules without any egui/App state.

use chrono::{DateTime, NaiveDate, NaiveDateTime, Utc};

use crate::api::{Album, Artist, Playlist, Track};
use crate::config::SortKey;

/// Key used for Alpha sorting: case-insensitive text with the entity's
/// id/uuid as a deterministic tie-break.
fn alpha_key(value: &str) -> String {
    value.to_lowercase()
}

/// Parses `added_at` timestamps (RFC 3339, then tolerant naive/date forms) into
/// UTC instants. Missing or unparseable dates are treated as absent (sorted
/// last).
fn parse_added_at(raw: Option<&str>) -> Option<DateTime<Utc>> {
    let raw = raw?.trim();
    if raw.is_empty() {
        return None;
    }
    if let Ok(parsed) = DateTime::parse_from_rfc3339(raw) {
        return Some(parsed.with_timezone(&Utc));
    }
    if let Ok(parsed) = NaiveDateTime::parse_from_str(raw, "%Y-%m-%dT%H:%M:%S") {
        return Some(parsed.and_utc());
    }
    NaiveDate::parse_from_str(raw, "%Y-%m-%d")
        .ok()
        .and_then(|date| date.and_hms_opt(0, 0, 0))
        .map(|naive| naive.and_utc())
}

/// Descending `added_at` comparator with missing/unparseable dates last and
/// equal dates left in their original order (stable sort).
fn compare_added_at_desc(a: Option<&str>, b: Option<&str>) -> std::cmp::Ordering {
    use std::cmp::Ordering;
    match (parse_added_at(a), parse_added_at(b)) {
        (Some(da), Some(db)) => db.cmp(&da),
        (Some(_), None) => Ordering::Less,
        (None, Some(_)) => Ordering::Greater,
        (None, None) => Ordering::Equal,
    }
}

/// Sorts tracks by title (Alpha), favorite date (Date, newest first) or
/// artist_name then title (Artist).
pub fn sort_tracks(tracks: &mut [Track], key: SortKey) {
    match key {
        SortKey::Alpha => tracks.sort_by(|a, b| {
            alpha_key(&a.title)
                .cmp(&alpha_key(&b.title))
                .then_with(|| a.id.cmp(&b.id))
        }),
        SortKey::Date => tracks
            .sort_by(|a, b| compare_added_at_desc(a.added_at.as_deref(), b.added_at.as_deref())),
        SortKey::Artist => tracks.sort_by(|a, b| {
            alpha_key(a.artist_name())
                .cmp(&alpha_key(b.artist_name()))
                .then_with(|| alpha_key(&a.title).cmp(&alpha_key(&b.title)))
                .then_with(|| a.id.cmp(&b.id))
        }),
    }
}

/// Sorts albums by title (Alpha), added date (Date, newest first) or artist
/// name then title (Artist).
pub fn sort_albums(albums: &mut [Album], key: SortKey) {
    match key {
        SortKey::Alpha => albums.sort_by(|a, b| {
            alpha_key(&a.title)
                .cmp(&alpha_key(&b.title))
                .then_with(|| a.id.cmp(&b.id))
        }),
        SortKey::Date => albums
            .sort_by(|a, b| compare_added_at_desc(a.added_at.as_deref(), b.added_at.as_deref())),
        SortKey::Artist => albums.sort_by(|a, b| {
            alpha_key(a.artist_name())
                .cmp(&alpha_key(b.artist_name()))
                .then_with(|| alpha_key(&a.title).cmp(&alpha_key(&b.title)))
                .then_with(|| a.id.cmp(&b.id))
        }),
    }
}

/// Sorts artists by name. `Artist` is not meaningful for artists and falls
/// back to Alpha; Date orders by added date descending (None last).
pub fn sort_artists(artists: &mut [Artist], key: SortKey) {
    match key {
        SortKey::Alpha | SortKey::Artist => artists.sort_by(|a, b| {
            alpha_key(&a.name)
                .cmp(&alpha_key(&b.name))
                .then_with(|| a.id.cmp(&b.id))
        }),
        SortKey::Date => artists
            .sort_by(|a, b| compare_added_at_desc(a.added_at.as_deref(), b.added_at.as_deref())),
    }
}

/// Sorts playlists by title. `Artist` falls back to Alpha; Date orders by
/// added date descending (None last).
pub fn sort_playlists(playlists: &mut [Playlist], key: SortKey) {
    match key {
        SortKey::Alpha | SortKey::Artist => playlists.sort_by(|a, b| {
            alpha_key(&a.title)
                .cmp(&alpha_key(&b.title))
                .then_with(|| a.uuid.cmp(&b.uuid))
        }),
        SortKey::Date => playlists
            .sort_by(|a, b| compare_added_at_desc(a.added_at.as_deref(), b.added_at.as_deref())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::ArtistRef;

    fn track(id: u64, title: &str, artist: &str, added_at: Option<&str>) -> Track {
        Track {
            id,
            title: title.to_owned(),
            artists: vec![ArtistRef {
                id: None,
                name: artist.to_owned(),
            }],
            added_at: added_at.map(str::to_owned),
            ..Track::default()
        }
    }

    fn album(id: u64, title: &str, artist: &str, added_at: Option<&str>) -> Album {
        Album {
            id,
            title: title.to_owned(),
            artist: Some(ArtistRef {
                id: None,
                name: artist.to_owned(),
            }),
            added_at: added_at.map(str::to_owned),
            ..Album::default()
        }
    }

    fn artist(id: u64, name: &str, added_at: Option<&str>) -> Artist {
        Artist {
            id,
            name: name.to_owned(),
            added_at: added_at.map(str::to_owned),
            ..Artist::default()
        }
    }

    fn playlist(uuid: &str, title: &str, added_at: Option<&str>) -> Playlist {
        Playlist {
            uuid: uuid.to_owned(),
            title: title.to_owned(),
            added_at: added_at.map(str::to_owned),
            ..Playlist::default()
        }
    }

    fn track_ids(tracks: &[Track]) -> Vec<u64> {
        tracks.iter().map(|track| track.id).collect()
    }

    fn album_ids(albums: &[Album]) -> Vec<u64> {
        albums.iter().map(|album| album.id).collect()
    }

    fn artist_ids(artists: &[Artist]) -> Vec<u64> {
        artists.iter().map(|artist| artist.id).collect()
    }

    fn playlist_uuids(playlists: &[Playlist]) -> Vec<&str> {
        playlists
            .iter()
            .map(|playlist| playlist.uuid.as_str())
            .collect()
    }

    #[test]
    fn sort_tracks_alpha_date_and_artist_with_missing_dates_last() {
        let original = vec![
            track(3, "zebra", "Beta", Some("2026-01-01T00:00:00Z")),
            track(1, "Apple", "alpha", None),
            track(2, "banana", "Gamma", Some("2026-03-01T10:00:00Z")),
            track(4, "Cherry", "Alpha", Some("2026-02-01T00:00:00Z")),
            // 2026-02-28T23:00:00-02:00 == 2026-03-01T01:00:00Z: between 2 and 4.
            track(5, "delta", "Delta", Some("2026-02-28T23:00:00-02:00")),
        ];

        let mut alpha = original.clone();
        sort_tracks(&mut alpha, SortKey::Alpha);
        assert_eq!(
            track_ids(&alpha),
            vec![1, 2, 4, 5, 3],
            "Alpha must order case-insensitively by title"
        );

        let mut date = original.clone();
        sort_tracks(&mut date, SortKey::Date);
        assert_eq!(
            track_ids(&date),
            vec![2, 5, 4, 3, 1],
            "Date must order added_at descending by instant with missing dates last"
        );

        let mut by_artist = original;
        sort_tracks(&mut by_artist, SortKey::Artist);
        assert_eq!(
            track_ids(&by_artist),
            vec![1, 4, 3, 5, 2],
            "Artist must order by artist_name then title, case-insensitively"
        );
    }

    #[test]
    fn sort_albums_by_artist_and_date() {
        let original = vec![
            album(1, "Night", "Muse", None),
            album(2, "Animals", "Pink Floyd", Some("2026-05-01T00:00:00Z")),
            album(3, "Absolution", "muse", Some("2026-06-01T00:00:00Z")),
            album(4, "Meddle", "Pink Floyd", Some("2026-04-01T00:00:00Z")),
            album(5, "Amnesiac", "Radiohead", Some("2026-05-01T00:00:00Z")),
        ];

        let mut alpha = original.clone();
        sort_albums(&mut alpha, SortKey::Alpha);
        assert_eq!(album_ids(&alpha), vec![3, 5, 2, 4, 1]);

        let mut date = original.clone();
        sort_albums(&mut date, SortKey::Date);
        assert_eq!(
            album_ids(&date),
            vec![3, 2, 5, 4, 1],
            "equal dates keep input order and missing dates go last"
        );

        let mut by_artist = original;
        sort_albums(&mut by_artist, SortKey::Artist);
        assert_eq!(
            album_ids(&by_artist),
            vec![3, 1, 2, 4, 5],
            "Artist must order albums by artist_name then title"
        );
    }

    #[test]
    fn sort_artists_alpha_and_playlists_alpha_fallback() {
        let original_artists = vec![
            artist(1, "radiohead", Some("2026-01-01T00:00:00Z")),
            artist(2, "Muse", None),
            artist(3, "ABBA", Some("2026-03-01T00:00:00Z")),
            artist(4, "Miles Davis", Some("2026-02-01T00:00:00Z")),
        ];

        let mut artists_alpha = original_artists.clone();
        sort_artists(&mut artists_alpha, SortKey::Alpha);
        assert_eq!(artist_ids(&artists_alpha), vec![3, 4, 2, 1]);

        let mut artists_fallback = original_artists.clone();
        sort_artists(&mut artists_fallback, SortKey::Artist);
        assert_eq!(
            artist_ids(&artists_fallback),
            vec![3, 4, 2, 1],
            "Artist key falls back to Alpha for artists"
        );

        let mut artists_date = original_artists;
        sort_artists(&mut artists_date, SortKey::Date);
        assert_eq!(
            artist_ids(&artists_date),
            vec![3, 4, 1, 2],
            "Date orders artists newest first with missing dates last"
        );

        let original_playlists = vec![
            playlist("c", "Roadtrip", Some("2026-02-01T00:00:00Z")),
            playlist("a", "chill", None),
            playlist("b", "Focus", Some("2026-01-01T00:00:00Z")),
            playlist("d", "Ambient", Some("2026-03-01T00:00:00Z")),
        ];

        let mut playlists_alpha = original_playlists.clone();
        sort_playlists(&mut playlists_alpha, SortKey::Alpha);
        assert_eq!(playlist_uuids(&playlists_alpha), vec!["d", "a", "b", "c"]);

        let mut playlists_fallback = original_playlists.clone();
        sort_playlists(&mut playlists_fallback, SortKey::Artist);
        assert_eq!(
            playlist_uuids(&playlists_fallback),
            vec!["d", "a", "b", "c"],
            "Artist key falls back to Alpha for playlists"
        );

        let mut playlists_date = original_playlists;
        sort_playlists(&mut playlists_date, SortKey::Date);
        assert_eq!(
            playlist_uuids(&playlists_date),
            vec!["d", "c", "b", "a"],
            "Date orders playlists newest first with missing dates last"
        );
    }

    #[test]
    fn sorts_are_stable_on_ties() {
        // Alpha ties break by id, regardless of input order.
        let mut tracks = vec![
            track(9, "Same", "Band", None),
            track(2, "same", "Band", None),
            track(5, "SAME", "Band", None),
        ];
        sort_tracks(&mut tracks, SortKey::Alpha);
        assert_eq!(track_ids(&tracks), vec![2, 5, 9]);

        // Identical id + key keep their relative input order (stable sort).
        let mut identical = vec![
            Track {
                id: 7,
                title: "Twin".to_owned(),
                duration: 111,
                ..Track::default()
            },
            Track {
                id: 7,
                title: "twin".to_owned(),
                duration: 222,
                ..Track::default()
            },
        ];
        sort_tracks(&mut identical, SortKey::Alpha);
        assert_eq!(
            identical.iter().map(|t| t.duration).collect::<Vec<_>>(),
            vec![111, 222]
        );

        // Date ties preserve input order; missing dates stay last but stable.
        let mut dated = vec![
            track(9, "A", "Band", Some("2026-01-01T00:00:00Z")),
            track(2, "B", "Band", Some("2026-01-01T00:00:00Z")),
            track(8, "C", "Band", None),
            track(3, "D", "Band", None),
        ];
        sort_tracks(&mut dated, SortKey::Date);
        assert_eq!(track_ids(&dated), vec![9, 2, 8, 3]);

        // Artist ties break by id; full ties keep input order.
        let mut by_artist = vec![
            track(4, "Song", "Band", None),
            track(1, "song", "band", None),
        ];
        sort_tracks(&mut by_artist, SortKey::Artist);
        assert_eq!(track_ids(&by_artist), vec![1, 4]);

        // Albums: Alpha ties by id, Date ties preserve input.
        let mut albums = vec![
            album(9, "Same", "Band", Some("2026-01-01T00:00:00Z")),
            album(2, "same", "Band", Some("2026-01-01T00:00:00Z")),
        ];
        let mut albums_alpha = albums.clone();
        sort_albums(&mut albums_alpha, SortKey::Alpha);
        assert_eq!(album_ids(&albums_alpha), vec![2, 9]);
        sort_albums(&mut albums, SortKey::Date);
        assert_eq!(album_ids(&albums), vec![9, 2]);

        // Artists: Alpha ties by id for both Alpha and the Artist fallback.
        let mut artists = vec![
            artist(5, "Muse", Some("2026-01-01T00:00:00Z")),
            artist(1, "muse", Some("2026-01-01T00:00:00Z")),
        ];
        sort_artists(&mut artists, SortKey::Artist);
        assert_eq!(artist_ids(&artists), vec![1, 5]);
        let mut artists_date = vec![
            artist(5, "Muse", Some("2026-01-01T00:00:00Z")),
            artist(1, "muse", Some("2026-01-01T00:00:00Z")),
        ];
        sort_artists(&mut artists_date, SortKey::Date);
        assert_eq!(artist_ids(&artists_date), vec![5, 1]);

        // Playlists: Alpha ties by uuid; Date ties preserve input.
        let mut playlists = vec![
            playlist("z", "Same", Some("2026-01-01T00:00:00Z")),
            playlist("a", "same", Some("2026-01-01T00:00:00Z")),
        ];
        let mut playlists_alpha = playlists.clone();
        sort_playlists(&mut playlists_alpha, SortKey::Alpha);
        assert_eq!(playlist_uuids(&playlists_alpha), vec!["a", "z"]);
        sort_playlists(&mut playlists, SortKey::Date);
        assert_eq!(playlist_uuids(&playlists), vec!["z", "a"]);
    }
}
