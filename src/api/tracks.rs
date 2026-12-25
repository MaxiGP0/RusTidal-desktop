//! Track detail, lyrics and the favourite-tracks collection.
//!
//! Endpoint shapes and JSON:API parsing rules are ported from Riptide's
//! `src/api/client/tracks.rs` and adapted to our [`ApiClient`] core helpers.

use serde_json::Value;

use super::*;

/// Parses one page of `/userCollectionTracks/me` (or a relationship page of
/// the same collection). Handles both the collection envelope
/// (`data.relationships.items.data`) and the flat relationship shape
/// (`data` as an array). Relationship item ids are always recorded as
/// membership even when the included track object is missing or unparseable.
fn parse_favorite_tracks_page(resp: &Value) -> (FavoriteTracks, Option<NextPage>) {
    let refs: Vec<&Value> = resp
        .get("data")
        .and_then(|data| {
            data.pointer("/relationships/items/data")
                .and_then(Value::as_array)
                .or_else(|| data.as_array())
        })
        .map(|refs| refs.iter().collect())
        .unwrap_or_default();
    let track_map = build_included_map(resp, "tracks");
    let artist_map = build_artist_map(resp);
    let album_map = build_included_map(resp, "albums");
    let artwork_map = build_included_map(resp, "artworks");

    let mut tracks = Vec::new();
    let mut member_ids = HashSet::new();
    for item_ref in refs {
        let Some(id) = item_ref.get("id").and_then(Value::as_str) else {
            continue;
        };
        if let Ok(member_id) = id.parse::<u64>() {
            member_ids.insert(member_id);
        }
        let Some(track_obj) = track_map.get(id) else {
            continue;
        };
        let Some(mut track) = build_track(id, track_obj, &artist_map) else {
            continue;
        };
        track.added_at = item_ref
            .pointer("/meta/addedAt")
            .and_then(Value::as_str)
            .map(str::to_owned);
        track.playlist_item_id = item_ref
            .pointer("/meta/itemId")
            .and_then(Value::as_str)
            .map(str::to_owned);
        if let Some(album) = track.album.as_mut()
            && let Some(album_obj) = album_map.get(&album.id.to_string())
        {
            if album.title.is_empty() {
                album.title = album_obj
                    .pointer("/attributes/title")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
            }
            if album.cover.is_none() {
                album.cover = resolve_cover_art(album_obj, &artwork_map);
            }
        }
        tracks.push(track);
    }
    (
        FavoriteTracks { tracks, member_ids },
        parse_next_page(resp, Some("items")),
    )
}

/// Parses `GET /tracks/{id}?include=albums.coverArt&include=artists`.
/// The album cover is resolved to a still image href, preferring IMAGE
/// artworks over animated VIDEO ones. Tolerant of missing/null fields.
fn parse_track_details(resp: &Value, fallback_id: u64) -> (Track, Option<String>) {
    let data = resp.get("data").filter(|data| data.is_object());
    let track_id = data
        .and_then(|data| data.get("id"))
        .and_then(Value::as_str)
        .and_then(|raw| raw.parse::<u64>().ok())
        .unwrap_or(fallback_id);
    let artist_map = build_included_map(resp, "artists");
    let album_map = build_included_map(resp, "albums");
    let artwork_map = build_included_map(resp, "artworks");

    let mut track = data
        .and_then(|data| build_track(&track_id.to_string(), data, &artist_map))
        .unwrap_or(Track {
            id: track_id,
            ..Track::default()
        });

    let album_id = track.album.as_ref().map(|album| album.id).unwrap_or(0);
    let album_obj = album_map.get(&album_id.to_string());
    let cover_url = match album_obj {
        Some(album_obj) => {
            if let Some(album) = build_album(
                Some(&album_id.to_string()),
                album_obj,
                &artist_map,
                &artwork_map,
            ) {
                track.album = Some(album);
            }
            resolve_cover_art(album_obj, &artwork_map)
                .or_else(|| first_still_artwork_href(&artwork_map))
        }
        None => first_still_artwork_href(&artwork_map),
    };
    if let Some(album) = track.album.as_mut() {
        album.cover = cover_url.clone();
    }
    (track, cover_url)
}

/// Parses the included lyrics object: `attributes.text` is the plain lyrics
/// and `attributes.lrcText` the LRC timed subtitles (with tolerant aliases).
fn parse_lyrics(resp: &Value) -> LyricsResponse {
    let Some(included) = resp.get("included").and_then(Value::as_array) else {
        return LyricsResponse::default();
    };
    let lyrics_obj = included
        .iter()
        .find(|item| item.get("type").and_then(Value::as_str) == Some("lyrics"))
        .or_else(|| included.first());
    let Some(attrs) = lyrics_obj.and_then(|obj| obj.get("attributes")) else {
        return LyricsResponse::default();
    };
    let lyrics = attrs
        .get("text")
        .and_then(Value::as_str)
        .or_else(|| attrs.get("lyrics").and_then(Value::as_str))
        .map(str::to_owned);
    let subtitles = attrs
        .get("lrcText")
        .and_then(Value::as_str)
        .or_else(|| attrs.get("subtitles").and_then(Value::as_str))
        .or_else(|| attrs.get("lrc").and_then(Value::as_str))
        .map(str::to_owned);
    LyricsResponse { lyrics, subtitles }
}

const FAVORITE_TRACK_GUIDANCE: (&str, &str) = (
    "set_favorite_track",
    "refresh favorites/tracks before retrying",
);

impl ApiClient {
    #[cfg(test)]
    pub async fn get_favorite_tracks(&self) -> Result<Vec<Track>, ApiError> {
        Ok(self.get_favorite_tracks_collection().await?.tracks)
    }

    /// Fetches favorite tracks with both renderable rows and authoritative
    /// relationship membership ids across all pages.
    pub async fn get_favorite_tracks_collection(&self) -> Result<FavoriteTracks, ApiError> {
        let params = [
            ("locale", "en-US".to_owned()),
            (
                "include",
                "items,items.artists,items.albums.coverArt".to_owned(),
            ),
        ];
        self.fetch_openapi_pages(
            "/userCollectionTracks/me",
            &params,
            Some("items,items.artists,items.albums.coverArt"),
            FavoriteTracks::default(),
            |resp, acc| {
                let (mut page, next) = parse_favorite_tracks_page(resp);
                acc.tracks.append(&mut page.tracks);
                acc.member_ids.extend(page.member_ids);
                next
            },
        )
        .await
    }

    pub async fn get_track_details(
        &self,
        track_id: u64,
    ) -> Result<(Track, Option<String>), ApiError> {
        let resp: Value = self
            .get_openapi(
                &format!("/tracks/{track_id}"),
                &[
                    ("include", "albums.coverArt".to_owned()),
                    ("include", "artists".to_owned()),
                ],
            )
            .await?;
        Ok(parse_track_details(&resp, track_id))
    }

    pub async fn get_track_lyrics(&self, track_id: u64) -> Result<LyricsResponse, ApiError> {
        let path = format!("/tracks/{track_id}/relationships/lyrics");
        match self
            .get_openapi::<Value>(&path, &[("include", "lyrics".to_owned())])
            .await
        {
            Ok(resp) => Ok(parse_lyrics(&resp)),
            Err(ApiError::Api { status: 404, .. }) => Ok(LyricsResponse::default()),
            Err(err) => Err(err),
        }
    }

    /// Optional-endpoint variant used by playback: keeps an auth-refresh
    /// rejection distinct from an ordinary resource failure so a lyrics-only
    /// 401 does not expire a still-valid session.
    pub(crate) async fn get_track_lyrics_optional(
        &self,
        track_id: u64,
    ) -> Result<LyricsResponse, OptionalApiError> {
        let path = format!("/tracks/{track_id}/relationships/lyrics");
        match self
            .get_openapi_optional::<Value>(&path, &[("include", "lyrics".to_owned())])
            .await
        {
            Ok(resp) => Ok(parse_lyrics(&resp)),
            Err(OptionalApiError::Request(ApiError::Api { status: 404, .. })) => {
                Ok(LyricsResponse::default())
            }
            Err(err) => Err(err),
        }
    }

    /// Sets or clears the favorite state of a track.
    ///
    /// Outcome-unknown errors (lost/truncated response, a 3xx redirect that
    /// is not followed, or a 5xx/429 answer) mean the favorite change may
    /// already have been applied: callers must reconcile/reload the favorite
    /// tracks collection before offering a retry instead of rolling back
    /// optimistic state (Task 12 UI does this). A definite pre-send connect
    /// failure stays plain [`ApiError::Transport`]; direct 4xx rejections
    /// stay ordinary [`ApiError::Api`] errors.
    pub async fn set_favorite_track(&self, track_id: u64, favorite: bool) -> Result<(), ApiError> {
        let body = serde_json::json!({"data": [{"id": track_id.to_string(), "type": "tracks"}]});
        let path = "/userCollectionTracks/me/relationships/items";
        let method = if favorite {
            Method::POST
        } else {
            Method::DELETE
        };
        self.send_mutation_raw(method, path, Some(&body), FAVORITE_TRACK_GUIDANCE)
            .await?;
        if favorite {
            tracing::debug!(track_id, "favorited track");
        } else {
            tracing::debug!(track_id, "unfavorited track");
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::test_support::*;
    use serde_json::json;
    use tokio::sync::mpsc::unbounded_channel;
    use wiremock::matchers::{
        bearer_token, body_json, method, path, query_param, query_param_is_missing,
    };
    use wiremock::{Mock, MockServer, ResponseTemplate};

    /// Trimmed capture of `GET /userCollectionTracks/me?include=items,items.artists,items.albums.coverArt`.
    const FAVORITE_TRACKS: &str = r#"{
      "data": {
        "id": "Hn4cnTxVVZDk",
        "type": "userCollectionTracks",
        "attributes": { "numberOfItems": 2 },
        "relationships": { "items": { "data": [
          { "id": "178390467", "type": "tracks", "meta": { "addedAt": "2026-08-13T16:40:12.607Z" } },
          { "id": "77712754",  "type": "tracks", "meta": { "addedAt": "2026-08-12T09:15:00.000Z" } }
        ] } }
      },
      "included": [
        { "id": "178390467", "type": "tracks",
          "attributes": {
            "title": "Lanterns", "duration": "PT3M58S",
            "mediaTags": ["HIRES_LOSSLESS", "LOSSLESS"],
            "trackNumber": 4, "discNumber": 1,
            "album": { "title": "Post Human: Survival Horror" }
          },
          "relationships": {
            "artists": { "data": [
              { "id": "3652937", "type": "artists" },
              { "id": "4761052", "type": "artists" },
              { "id": "9999999", "type": "artists" }
            ] },
            "albums": { "data": [ { "id": "178390460", "type": "albums" } ] }
          } },
        { "id": "77712754", "type": "tracks",
          "attributes": {
            "title": "Hail to the King", "duration": "PT5M04S",
            "mediaTags": ["LOSSLESS"], "trackNumber": 1, "volumeNumber": 2
          },
          "relationships": { "artists": { "data": [
            { "id": "19368", "type": "artists" }
          ] } } },
        { "id": "3652937", "type": "artists", "attributes": { "name": "Bring Me The Horizon" } },
        { "id": "4761052", "type": "artists", "attributes": { "name": "BABYMETAL" } },
        { "id": "19368", "type": "artists", "attributes": { "name": "Avenged Sevenfold" } }
      ]
    }"#;

    const FAVORITE_TRACKS_PAGE_1: &str = r#"{
      "data": {
        "id": "me", "type": "userCollectionTracks",
        "attributes": { "numberOfItems": 2 },
        "relationships": { "items": { "data": [
          { "id": "101", "type": "tracks", "meta": { "addedAt": "2026-01-02T00:00:00Z" } }
        ] } }
      },
      "links": { "meta": { "nextCursor": "cursor-2" } },
      "included": [
        { "id": "101", "type": "tracks",
          "attributes": { "title": "Page One", "duration": "PT1M" } }
      ]
    }"#;

    const FAVORITE_TRACKS_PAGE_2: &str = r#"{
      "data": {
        "id": "me", "type": "userCollectionTracks",
        "attributes": { "numberOfItems": 2 },
        "relationships": { "items": { "data": [
          { "id": "202", "type": "tracks", "meta": { "addedAt": "2026-01-03T00:00:00Z" } }
        ] } }
      },
      "included": [
        { "id": "202", "type": "tracks",
          "attributes": { "title": "Page Two", "duration": "PT2M" } }
      ]
    }"#;

    /// Trimmed capture of `GET /tracks/178385845?include=albums.coverArt&include=artists`.
    /// The album has an animated cover: a video and a still artwork are both
    /// referenced (video first on purpose) and both included.
    const TRACK_DETAILS: &str = r#"{
      "data": {
        "id": "178385845", "type": "tracks",
        "attributes": {
          "title": "This Is The House That Doubt Built", "duration": "PT3M30S",
          "mediaTags": ["LOSSLESS"], "trackNumber": 5, "discNumber": 1
        },
        "relationships": {
          "albums": { "data": [ { "id": "178385841", "type": "albums" } ] },
          "artists": { "data": [ { "id": "8847", "type": "artists" } ] }
        }
      },
      "included": [
        { "id": "178385841", "type": "albums",
          "attributes": { "title": "What Separates Me From You", "releaseDate": "2010-11-16" },
          "relationships": { "coverArt": { "data": [
            { "id": "2xpmpdbly5B68vNePONEFl", "type": "artworks" },
            { "id": "2xpmpI1s9DzIMW9j8kARIP", "type": "artworks" }
          ] } } },
        { "id": "2xpmpdbly5B68vNePONEFl", "type": "artworks", "attributes": {
          "mediaType": "VIDEO",
          "files": [{ "href": "https://resources.tidal.com/videos/d0ba6937/320x320.mp4",
                      "meta": { "width": 320, "height": 320 } }] } },
        { "id": "2xpmpI1s9DzIMW9j8kARIP", "type": "artworks", "attributes": {
          "mediaType": "IMAGE",
          "files": [
            { "href": "https://resources.tidal.com/images/d0ba6937/160x160.jpg",
              "meta": { "width": 160, "height": 160 } },
            { "href": "https://resources.tidal.com/images/d0ba6937/320x320.jpg",
              "meta": { "width": 320, "height": 320 } },
            { "href": "https://resources.tidal.com/images/d0ba6937/1080x1080.jpg",
              "meta": { "width": 1080, "height": 1080 } }
          ] } },
        { "id": "8847", "type": "artists", "attributes": { "name": "A Day To Remember" } }
      ]
    }"#;

    #[tokio::test]
    async fn favorite_tracks_parses_items_added_at_and_item_ids() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/v2/userCollectionTracks/me"))
            .and(bearer_token("test-token"))
            .and(query_param("countryCode", "US"))
            .and(query_param("locale", "en-US"))
            .and(query_param(
                "include",
                "items,items.artists,items.albums.coverArt",
            ))
            .and(query_param_is_missing("page[cursor]"))
            .respond_with(ResponseTemplate::new(200).set_body_json(fixture(FAVORITE_TRACKS)))
            .expect(1)
            .mount(&server)
            .await;

        let (client, _rx) = test_client(&server);
        let tracks = client
            .get_favorite_tracks()
            .await
            .expect("favorite tracks should parse");

        assert_eq!(tracks.len(), 2);
        assert_eq!(
            tracks.iter().map(|track| track.id).collect::<Vec<_>>(),
            [178390467, 77712754]
        );
        assert_eq!(
            tracks[0].added_at.as_deref(),
            Some("2026-08-13T16:40:12.607Z")
        );
        assert_eq!(
            tracks[1].added_at.as_deref(),
            Some("2026-08-12T09:15:00.000Z")
        );
        assert_eq!(tracks[0].title, "Lanterns");
        assert_eq!(tracks[0].duration, 238);
        assert_eq!(tracks[0].artist_name(), "Bring Me The Horizon");
        assert_eq!(
            tracks[0].artist_names(),
            "Bring Me The Horizon, BABYMETAL",
            "unresolved artist ids are skipped"
        );
        assert_eq!(tracks[0].quality_badge(), Some("MAX"));
        assert_eq!(tracks[0].album_id(), Some(178390460));
        assert_eq!(tracks[0].album_title(), "Post Human: Survival Horror");
        assert_eq!(tracks[0].track_number, Some(4));
        assert_eq!(tracks[0].disc_number, Some(1));
        assert_eq!(tracks[0].playlist_item_id, None);

        assert_eq!(tracks[1].title, "Hail to the King");
        assert_eq!(tracks[1].duration, 304);
        assert_eq!(tracks[1].artist_names(), "Avenged Sevenfold");
        assert_eq!(tracks[1].quality_badge(), Some("HI-FI"));
        assert_eq!(tracks[1].album_id(), None);
        assert_eq!(tracks[1].album_title(), "");
        assert_eq!(tracks[1].track_number, Some(1));
        assert_eq!(tracks[1].disc_number, Some(2), "volumeNumber fallback");

        let requests = requests_to(&server, "/v2/userCollectionTracks/me").await;
        assert_eq!(requests.len(), 1);
        assert_eq!(
            query_pairs(&requests[0]),
            vec![
                ("countryCode".to_owned(), "US".to_owned()),
                ("locale".to_owned(), "en-US".to_owned()),
                (
                    "include".to_owned(),
                    "items,items.artists,items.albums.coverArt".to_owned()
                ),
            ]
        );
    }

    #[tokio::test]
    async fn favorite_tracks_follows_next_cursor_pages() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/v2/userCollectionTracks/me"))
            .and(query_param("countryCode", "US"))
            .and(query_param("locale", "en-US"))
            .and(query_param(
                "include",
                "items,items.artists,items.albums.coverArt",
            ))
            .and(query_param_is_missing("page[cursor]"))
            .respond_with(ResponseTemplate::new(200).set_body_json(fixture(FAVORITE_TRACKS_PAGE_1)))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/v2/userCollectionTracks/me"))
            .and(query_param("countryCode", "US"))
            .and(query_param("locale", "en-US"))
            .and(query_param(
                "include",
                "items,items.artists,items.albums.coverArt",
            ))
            .and(query_param("page[cursor]", "cursor-2"))
            .respond_with(ResponseTemplate::new(200).set_body_json(fixture(FAVORITE_TRACKS_PAGE_2)))
            .expect(1)
            .mount(&server)
            .await;

        let (client, _rx) = test_client(&server);
        let tracks = client
            .get_favorite_tracks()
            .await
            .expect("cursor pagination should follow nextCursor");

        assert_eq!(
            tracks.iter().map(|track| track.id).collect::<Vec<_>>(),
            [101, 202]
        );
        assert_eq!(tracks[0].title, "Page One");
        assert_eq!(tracks[1].added_at.as_deref(), Some("2026-01-03T00:00:00Z"));

        let requests = requests_to(&server, "/v2/userCollectionTracks/me").await;
        assert_eq!(requests.len(), 2);
        assert_eq!(
            query_values(&requests[1], "page[cursor]"),
            ["cursor-2"],
            "second page sends the cursor returned by the first"
        );
    }

    #[tokio::test]
    async fn favorite_tracks_pagination_stops_on_repeated_cursor() {
        let server = MockServer::start().await;
        const PAGE: &str = r#"{
          "data": { "relationships": { "items": { "data": [
            { "id": "101", "type": "tracks", "meta": { "addedAt": "2026-01-02T00:00:00Z" } }
          ] } } },
          "links": { "meta": { "nextCursor": "same-cursor" } },
          "included": [
            { "id": "101", "type": "tracks", "attributes": { "title": "Loop", "duration": "PT1M" } }
          ]
        }"#;
        Mock::given(method("GET"))
            .and(path("/v2/userCollectionTracks/me"))
            .and(query_param_is_missing("page[cursor]"))
            .respond_with(ResponseTemplate::new(200).set_body_json(fixture(PAGE)))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/v2/userCollectionTracks/me"))
            .and(query_param("page[cursor]", "same-cursor"))
            .respond_with(ResponseTemplate::new(200).set_body_json(fixture(PAGE)))
            .expect(1)
            .mount(&server)
            .await;

        let (client, _rx) = test_client(&server);
        let err = client
            .get_favorite_tracks()
            .await
            .expect_err("a pagination loop must not be reported as a complete result");
        match err {
            ApiError::Api { status, message } => {
                assert_eq!(status, 508, "{message}");
                assert!(message.contains("pagination loop"), "{message}");
            }
            other => panic!("expected Api 508 pagination loop, got {other:?}"),
        }
        assert_eq!(
            requests_to(&server, "/v2/userCollectionTracks/me")
                .await
                .len(),
            2,
            "the repeated cursor page must be detected before fetching it again"
        );
    }

    #[test]
    fn lyrics_text_null_falls_back_to_lyrics_alias() {
        let parsed = parse_lyrics(&json!({
            "included": [{
                "type": "lyrics",
                "attributes": {
                    "text": null,
                    "lyrics": "Alias plain lyrics",
                    "subtitles": "[00:01.00] Alias timed lyrics"
                }
            }]
        }));
        assert_eq!(parsed.lyrics.as_deref(), Some("Alias plain lyrics"));
        assert_eq!(
            parsed.subtitles.as_deref(),
            Some("[00:01.00] Alias timed lyrics")
        );

        let preferred = parse_lyrics(&json!({
            "included": [{
                "type": "lyrics",
                "attributes": { "text": "Primary text", "lyrics": "Alias text" }
            }]
        }));
        assert_eq!(
            preferred.lyrics.as_deref(),
            Some("Primary text"),
            "a non-null text string keeps precedence over the lyrics alias"
        );
    }

    #[tokio::test]
    async fn track_details_picks_still_cover_over_animated() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/v2/tracks/178385845"))
            .and(bearer_token("test-token"))
            .and(query_param("countryCode", "US"))
            .and(query_param("include", "albums.coverArt"))
            .and(query_param("include", "artists"))
            .respond_with(ResponseTemplate::new(200).set_body_json(fixture(TRACK_DETAILS)))
            .expect(1)
            .mount(&server)
            .await;

        let (client, _rx) = test_client(&server);
        let (track, cover_url) = client
            .get_track_details(178385845)
            .await
            .expect("track details should parse");

        let still = "https://resources.tidal.com/images/d0ba6937/320x320.jpg";
        assert_eq!(cover_url.as_deref(), Some(still));
        assert_eq!(track.id, 178385845);
        assert_eq!(track.title, "This Is The House That Doubt Built");
        assert_eq!(track.duration, 210);
        assert_eq!(track.artist_names(), "A Day To Remember");
        assert_eq!(track.quality_badge(), Some("HI-FI"));
        assert_eq!(track.track_number, Some(5));
        assert_eq!(track.disc_number, Some(1));
        assert_eq!(track.album_id(), Some(178385841));
        assert_eq!(track.album_title(), "What Separates Me From You");
        assert_eq!(track.cover(), Some(still));
        assert_eq!(
            track
                .album
                .as_ref()
                .and_then(|album| album.release_date.as_deref()),
            Some("2010-11-16")
        );

        let requests = requests_to(&server, "/v2/tracks/178385845").await;
        assert_eq!(requests.len(), 1);
        assert_eq!(
            query_pairs(&requests[0]),
            vec![
                ("countryCode".to_owned(), "US".to_owned()),
                ("include".to_owned(), "albums.coverArt".to_owned()),
                ("include".to_owned(), "artists".to_owned()),
            ]
        );
    }

    #[tokio::test]
    async fn lyrics_parses_subtitles_and_plain_and_404_is_empty() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/v2/tracks/111/relationships/lyrics"))
            .and(bearer_token("test-token"))
            .and(query_param("countryCode", "US"))
            .and(query_param("include", "lyrics"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "data": { "id": "111", "type": "tracks" },
                "included": [{
                    "id": "111", "type": "lyrics",
                    "attributes": {
                        "text": "These are the plain lyrics",
                        "lrcText": "[00:01.00] These are the timed lyrics"
                    }
                }]
            })))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/v2/tracks/222/relationships/lyrics"))
            .and(query_param("countryCode", "US"))
            .and(query_param("include", "lyrics"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "data": { "id": "222", "type": "tracks" },
                "included": [{
                    "id": "222", "type": "lyrics",
                    "attributes": { "text": "Only plain lyrics" }
                }]
            })))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/v2/tracks/333/relationships/lyrics"))
            .and(query_param("countryCode", "US"))
            .and(query_param("include", "lyrics"))
            .respond_with(
                ResponseTemplate::new(404)
                    .set_body_json(json!({"errors": [{"detail": "Not found"}]})),
            )
            .expect(1)
            .mount(&server)
            .await;

        let (client, _rx) = test_client(&server);

        let both = client
            .get_track_lyrics(111)
            .await
            .expect("lyrics with subtitles");
        assert_eq!(both.lyrics.as_deref(), Some("These are the plain lyrics"));
        assert_eq!(
            both.subtitles.as_deref(),
            Some("[00:01.00] These are the timed lyrics")
        );

        let plain = client.get_track_lyrics(222).await.expect("plain lyrics");
        assert_eq!(plain.lyrics.as_deref(), Some("Only plain lyrics"));
        assert_eq!(plain.subtitles, None);

        let missing = client
            .get_track_lyrics(333)
            .await
            .expect("404 maps to an empty lyrics response");
        assert_eq!(missing.lyrics, None);
        assert_eq!(missing.subtitles, None);

        assert_eq!(
            requests_to(&server, "/v2/tracks/111/relationships/lyrics")
                .await
                .len(),
            1
        );
        assert_eq!(
            query_pairs(&requests_to(&server, "/v2/tracks/111/relationships/lyrics").await[0]),
            vec![
                ("countryCode".to_owned(), "US".to_owned()),
                ("include".to_owned(), "lyrics".to_owned()),
            ]
        );
    }

    #[test]
    fn parsers_tolerate_missing_and_null_fields() {
        // Null mediaMetadata, missing duration, missing/null artists, numeric
        // duration fallback and string track numbers.
        let resp = json!({
            "data": { "relationships": { "items": { "data": [
                { "id": "1", "type": "tracks" },
                { "id": "2", "type": "tracks", "meta": { "addedAt": null } }
            ] } } },
            "included": [
                { "id": "1", "type": "tracks", "attributes": {
                    "title": "Missing bits",
                    "duration": null,
                    "mediaMetadata": null,
                    "mediaTags": null,
                    "trackNumber": null
                }, "relationships": { "artists": { "data": null }, "albums": null } },
                { "id": "2", "type": "tracks", "attributes": {
                    "title": "Numeric bits",
                    "duration": 245,
                    "trackNumber": "3",
                    "volumeNumber": 2
                }, "relationships": null }
            ]
        });
        let (parsed, next) = parse_favorite_tracks_page(&resp);
        assert!(next.is_none());
        let tracks = parsed.tracks;
        assert_eq!(
            parsed.member_ids,
            std::collections::HashSet::from([1, 2]),
            "membership ids are collected for every relationship item"
        );
        assert_eq!(tracks.len(), 2);
        assert_eq!(tracks[0].duration, 0);
        assert!(tracks[0].artists.is_empty());
        assert!(tracks[0].artist.is_none());
        assert!(tracks[0].media_metadata.is_none());
        assert!(tracks[0].album.is_none());
        assert!(tracks[0].added_at.is_none());
        assert_eq!(tracks[0].track_number, None);
        assert_eq!(tracks[0].disc_number, None);
        assert_eq!(tracks[1].duration, 245, "numeric duration is seconds");
        assert_eq!(tracks[1].track_number, Some(3));
        assert_eq!(tracks[1].disc_number, Some(2));
        assert!(tracks[1].artists.is_empty());

        // included: null and missing relationships do not panic, and the
        // relationship id remains authoritative membership even without a row.
        let null_included = json!({
            "data": { "relationships": { "items": { "data": [
                { "id": "1", "type": "tracks" }
            ] } } },
            "included": null
        });
        let (parsed, next) = parse_favorite_tracks_page(&null_included);
        assert!(parsed.tracks.is_empty());
        assert_eq!(parsed.member_ids, std::collections::HashSet::from([1]));
        assert!(next.is_none());

        // An included track object can be absent even though the relationship
        // item is present: membership must include its id while rows omit it.
        let missing_included = json!({
            "data": { "relationships": { "items": { "data": [
                { "id": "10", "type": "tracks" },
                { "id": "11", "type": "tracks" }
            ] } } },
            "included": [
                { "id": "10", "type": "tracks", "attributes": { "title": "Present" } }
            ]
        });
        let (parsed, _) = parse_favorite_tracks_page(&missing_included);
        assert_eq!(parsed.tracks.len(), 1);
        assert_eq!(parsed.tracks[0].id, 10);
        assert_eq!(
            parsed.member_ids,
            std::collections::HashSet::from([10, 11]),
            "a missing included track must still prove membership"
        );

        // Track details with null included and sparse attributes.
        let sparse_details = json!({
            "data": {
                "id": "9", "type": "tracks",
                "attributes": { "title": "Sparse", "duration": null, "mediaMetadata": null },
                "relationships": null
            },
            "included": null
        });
        let (track, cover) = parse_track_details(&sparse_details, 9);
        assert_eq!(track.id, 9);
        assert_eq!(track.title, "Sparse");
        assert_eq!(track.duration, 0);
        assert!(track.artists.is_empty());
        assert!(track.media_metadata.is_none());
        assert!(cover.is_none());

        let (track, cover) = parse_track_details(&json!({}), 55);
        assert_eq!(track.id, 55);
        assert_eq!(track.duration, 0);
        assert!(cover.is_none());

        let (parsed, next) = parse_favorite_tracks_page(&json!({}));
        assert!(parsed.tracks.is_empty());
        assert!(parsed.member_ids.is_empty());
        assert!(next.is_none());

        assert_eq!(parse_lyrics(&json!({})).lyrics, None);
        assert_eq!(parse_lyrics(&json!({"included": null})).subtitles, None);
        let parsed = parse_lyrics(&json!({
            "included": [{"type": "lyrics", "attributes": null}]
        }));
        assert!(parsed.lyrics.is_none());
        assert!(parsed.subtitles.is_none());
    }

    #[tokio::test]
    async fn favorite_track_album_follow_add_and_remove_request_shapes() {
        let server = MockServer::start().await;

        let cases = [
            (
                "POST",
                "/v2/userCollectionTracks/me/relationships/items",
                json!({"data": [{"id": "101", "type": "tracks"}]}),
            ),
            (
                "DELETE",
                "/v2/userCollectionTracks/me/relationships/items",
                json!({"data": [{"id": "101", "type": "tracks"}]}),
            ),
            (
                "POST",
                "/v2/userCollectionAlbums/me/relationships/items",
                json!({"data": [{"id": "202", "type": "albums"}]}),
            ),
            (
                "DELETE",
                "/v2/userCollectionAlbums/me/relationships/items",
                json!({"data": [{"id": "202", "type": "albums"}]}),
            ),
            (
                "POST",
                "/v2/userCollectionArtists/me/relationships/items",
                json!({"data": [{"id": "303", "type": "artists"}]}),
            ),
            (
                "DELETE",
                "/v2/userCollectionArtists/me/relationships/items",
                json!({"data": [{"id": "303", "type": "artists"}]}),
            ),
        ];
        for (method_name, path_value, body) in &cases {
            Mock::given(method(*method_name))
                .and(path(*path_value))
                .and(bearer_token("test-token"))
                .and(query_param("countryCode", "US"))
                .and(body_json((*body).clone()))
                .respond_with(ResponseTemplate::new(204))
                .expect(1)
                .mount(&server)
                .await;
        }

        let (client, _rx) = test_client(&server);
        client
            .set_favorite_track(101, true)
            .await
            .expect("favorite track POST");
        client
            .set_favorite_track(101, false)
            .await
            .expect("favorite track DELETE");
        client
            .set_favorite_album(202, true)
            .await
            .expect("favorite album POST");
        client
            .set_favorite_album(202, false)
            .await
            .expect("favorite album DELETE");
        client
            .set_follow_artist(303, true)
            .await
            .expect("follow artist POST");
        client
            .set_follow_artist(303, false)
            .await
            .expect("follow artist DELETE");

        let requests = recorded(&server).await;
        assert_eq!(requests.len(), 6);
        for (request, (method_name, path_value, body)) in requests.iter().zip(cases.iter()) {
            assert_eq!(request.method.as_str(), *method_name);
            assert_eq!(request.url.path(), *path_value);
            assert_eq!(
                query_pairs(request),
                vec![("countryCode".to_owned(), "US".to_owned())]
            );
            let sent: serde_json::Value =
                serde_json::from_slice(&request.body).expect("JSON request body");
            assert_eq!(&sent, body);
        }
    }

    async fn raw_mutation_client(
        response: Option<String>,
    ) -> (ApiClient, tokio::task::JoinHandle<()>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind local listener");
        let address = listener.local_addr().expect("local address");
        let server_task = tokio::spawn(async move {
            use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
            if let Ok((mut stream, _)) = listener.accept().await {
                let mut buf = [0u8; 2048];
                let _ = stream.read(&mut buf).await;
                if let Some(response) = response {
                    let _ = stream.write_all(response.as_bytes()).await;
                    let _ = stream.shutdown().await;
                }
                drop(stream);
            }
        });
        let base = format!("http://{address}");
        let (tx, _rx) = unbounded_channel();
        let client = ApiClient::new(
            &test_config(),
            Endpoints {
                auth: format!("{base}/oauth2"),
                v1: format!("{base}/v1"),
                v2: format!("{base}/v2"),
            },
            tx,
        );
        (client, server_task)
    }

    fn assert_favorite_outcome_unknown(err: ApiError, operation: &str, recovery: &str) {
        match err {
            ApiError::Transport(message) => {
                assert!(
                    message.contains(&format!("{operation}: outcome unknown")),
                    "{message}"
                );
                assert!(message.contains(recovery), "{message}");
                assert!(!message.contains("127.0.0.1"), "URL leaked: {message}");
            }
            other => panic!("expected Transport outcome-unknown error, got {other:?}"),
        }
    }

    fn assert_plain_transport(err: ApiError) {
        match err {
            ApiError::Transport(message) => {
                assert!(!message.contains("outcome unknown"), "{message}");
                assert!(!message.contains("refresh"), "{message}");
            }
            other => panic!("expected plain Transport error, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn favorite_and_follow_lost_response_report_outcome_unknown() {
        let (client, task) = raw_mutation_client(None).await;
        let err = client
            .set_favorite_track(101, true)
            .await
            .expect_err("lost response for favorite track");
        assert_favorite_outcome_unknown(
            err,
            "set_favorite_track",
            "refresh favorites/tracks before retrying",
        );
        task.await.expect("raw listener");

        let (client, task) = raw_mutation_client(None).await;
        let err = client
            .set_favorite_album(202, false)
            .await
            .expect_err("lost response for favorite album");
        assert_favorite_outcome_unknown(
            err,
            "set_favorite_album",
            "refresh favorites/albums before retrying",
        );
        task.await.expect("raw listener");

        let (client, task) = raw_mutation_client(None).await;
        let err = client
            .set_follow_artist(303, true)
            .await
            .expect_err("lost response for follow artist");
        assert_favorite_outcome_unknown(
            err,
            "set_follow_artist",
            "refresh following/artists before retrying",
        );
        task.await.expect("raw listener");
    }

    #[tokio::test]
    async fn favorite_and_follow_truncated_success_body_report_outcome_unknown() {
        let truncated = "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 100\r\nConnection: close\r\n\r\n{\"ok\":".to_owned();

        let (client, task) = raw_mutation_client(Some(truncated.clone())).await;
        let err = client
            .set_favorite_track(101, false)
            .await
            .expect_err("truncated success for favorite track");
        assert_favorite_outcome_unknown(
            err,
            "set_favorite_track",
            "refresh favorites/tracks before retrying",
        );
        task.await.expect("raw listener");

        let (client, task) = raw_mutation_client(Some(truncated.clone())).await;
        let err = client
            .set_favorite_album(202, true)
            .await
            .expect_err("truncated success for favorite album");
        assert_favorite_outcome_unknown(
            err,
            "set_favorite_album",
            "refresh favorites/albums before retrying",
        );
        task.await.expect("raw listener");

        let (client, task) = raw_mutation_client(Some(truncated)).await;
        let err = client
            .set_follow_artist(303, false)
            .await
            .expect_err("truncated success for follow artist");
        assert_favorite_outcome_unknown(
            err,
            "set_follow_artist",
            "refresh following/artists before retrying",
        );
        task.await.expect("raw listener");
    }

    #[tokio::test]
    async fn favorite_and_follow_connect_refused_stay_plain_transport() {
        let closed = std::net::TcpListener::bind("127.0.0.1:0").expect("bind ephemeral port");
        let closed_address = closed.local_addr().expect("local address");
        drop(closed);
        let closed_base = format!("http://{closed_address}");
        let (tx, _rx) = unbounded_channel();
        let client = ApiClient::new(
            &test_config(),
            Endpoints {
                auth: format!("{closed_base}/oauth2"),
                v1: format!("{closed_base}/v1"),
                v2: format!("{closed_base}/v2"),
            },
            tx,
        );

        assert_plain_transport(
            client
                .set_favorite_track(101, true)
                .await
                .expect_err("connect refused favorite track"),
        );
        assert_plain_transport(
            client
                .set_favorite_album(202, false)
                .await
                .expect_err("connect refused favorite album"),
        );
        assert_plain_transport(
            client
                .set_follow_artist(303, true)
                .await
                .expect_err("connect refused follow artist"),
        );
    }

    #[tokio::test]
    async fn favorite_and_follow_direct_4xx_stay_ordinary_api_errors() {
        fn assert_ordinary(err: ApiError, expected_status: u16, detail: &str) {
            match err {
                ApiError::Api { status, message } => {
                    assert_eq!(status, expected_status);
                    assert!(message.contains(detail), "{message}");
                    assert!(!message.contains("outcome unknown"), "{message}");
                    assert!(!message.contains("refresh"), "{message}");
                }
                other => panic!("expected ordinary Api error, got {other:?}"),
            }
        }

        let server = MockServer::start().await;
        for (verb, path_value, status, detail) in [
            (
                "POST",
                "/v2/userCollectionTracks/me/relationships/items",
                403u16,
                "Forbidden track",
            ),
            (
                "DELETE",
                "/v2/userCollectionTracks/me/relationships/items",
                400,
                "Bad track",
            ),
            (
                "POST",
                "/v2/userCollectionAlbums/me/relationships/items",
                400,
                "Bad album",
            ),
            (
                "DELETE",
                "/v2/userCollectionAlbums/me/relationships/items",
                403,
                "Forbidden album",
            ),
            (
                "POST",
                "/v2/userCollectionArtists/me/relationships/items",
                403,
                "Forbidden follow",
            ),
            (
                "DELETE",
                "/v2/userCollectionArtists/me/relationships/items",
                400,
                "Bad follow",
            ),
        ] {
            Mock::given(method(verb))
                .and(path(path_value))
                .and(bearer_token("test-token"))
                .and(query_param("countryCode", "US"))
                .respond_with(
                    ResponseTemplate::new(status)
                        .set_body_json(json!({"errors": [{"detail": detail}]})),
                )
                .expect(1)
                .mount(&server)
                .await;
        }

        let (client, _rx) = test_client(&server);
        assert_ordinary(
            client
                .set_favorite_track(101, true)
                .await
                .expect_err("direct 403 favorite"),
            403,
            "Forbidden track",
        );
        assert_ordinary(
            client
                .set_favorite_track(101, false)
                .await
                .expect_err("direct 400 unfavorite"),
            400,
            "Bad track",
        );
        assert_ordinary(
            client
                .set_favorite_album(202, true)
                .await
                .expect_err("direct 400 favorite album"),
            400,
            "Bad album",
        );
        assert_ordinary(
            client
                .set_favorite_album(202, false)
                .await
                .expect_err("direct 403 unfavorite album"),
            403,
            "Forbidden album",
        );
        assert_ordinary(
            client
                .set_follow_artist(303, true)
                .await
                .expect_err("direct 403 follow"),
            403,
            "Forbidden follow",
        );
        assert_ordinary(
            client
                .set_follow_artist(303, false)
                .await
                .expect_err("direct 400 unfollow"),
            400,
            "Bad follow",
        );
    }

    #[tokio::test]
    async fn favorite_and_follow_server_errors_report_outcome_unknown() {
        fn assert_unknown_http(
            err: ApiError,
            expected_status: u16,
            operation: &str,
            recovery: &str,
        ) {
            match err {
                ApiError::Api { status, message } => {
                    assert_eq!(status, expected_status);
                    assert!(
                        message.contains(&format!("{operation}: outcome unknown")),
                        "{message}"
                    );
                    assert!(message.contains(recovery), "{message}");
                }
                other => panic!("expected Api outcome-unknown error, got {other:?}"),
            }
        }

        let server = MockServer::start().await;
        for (verb, path_value, status, detail) in [
            (
                "POST",
                "/v2/userCollectionTracks/me/relationships/items",
                500u16,
                "Internal favorite",
            ),
            (
                "DELETE",
                "/v2/userCollectionAlbums/me/relationships/items",
                429,
                "Slow album",
            ),
            (
                "POST",
                "/v2/userCollectionArtists/me/relationships/items",
                503,
                "Unavailable follow",
            ),
        ] {
            Mock::given(method(verb))
                .and(path(path_value))
                .and(bearer_token("test-token"))
                .and(query_param("countryCode", "US"))
                .respond_with(
                    ResponseTemplate::new(status)
                        .set_body_json(json!({"errors": [{"detail": detail}]})),
                )
                .expect(1)
                .mount(&server)
                .await;
        }

        let (client, _rx) = test_client(&server);
        assert_unknown_http(
            client
                .set_favorite_track(101, true)
                .await
                .expect_err("500 favorite"),
            500,
            "set_favorite_track",
            "refresh favorites/tracks before retrying",
        );
        assert_unknown_http(
            client
                .set_favorite_album(202, false)
                .await
                .expect_err("429 favorite album"),
            429,
            "set_favorite_album",
            "refresh favorites/albums before retrying",
        );
        assert_unknown_http(
            client
                .set_follow_artist(303, true)
                .await
                .expect_err("503 follow"),
            503,
            "set_follow_artist",
            "refresh following/artists before retrying",
        );
    }

    #[tokio::test]
    async fn set_favorite_track_redirect_307_is_outcome_unknown_not_replayed() {
        let server = MockServer::start().await;
        let redirect_target = format!("{}/redirected-favorite", server.uri());
        Mock::given(method("POST"))
            .and(path("/v2/userCollectionTracks/me/relationships/items"))
            .and(bearer_token("test-token"))
            .and(query_param("countryCode", "US"))
            .respond_with(ResponseTemplate::new(307).insert_header("Location", redirect_target))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/redirected-favorite"))
            .respond_with(
                ResponseTemplate::new(401)
                    .set_body_json(json!({"errors": [{"detail": "Unauthorized"}]})),
            )
            .mount(&server)
            .await;

        let (client, _rx) = test_client(&server);
        let err = client
            .set_favorite_track(101, true)
            .await
            .expect_err("a 307 redirect on favorite must not be followed");

        match err {
            ApiError::Transport(message) => {
                assert!(
                    message.contains("set_favorite_track: outcome unknown"),
                    "{message}"
                );
                assert!(
                    message.contains("refresh favorites/tracks before retrying"),
                    "{message}"
                );
                assert!(message.contains("307"), "status missing: {message}");
                assert!(message.contains("not replayed"), "{message}");
                assert!(message.contains("redirect"), "{message}");
            }
            other => panic!("expected Transport outcome-unknown error, got {other:?}"),
        }
        assert_eq!(
            requests_to(&server, "/v2/userCollectionTracks/me/relationships/items")
                .await
                .len(),
            1
        );
        assert!(
            requests_to(&server, "/redirected-favorite")
                .await
                .is_empty(),
            "the redirect target must receive zero requests"
        );
        assert!(requests_to(&server, "/oauth2/token").await.is_empty());
    }

    #[tokio::test]
    async fn set_favorite_album_redirect_308_is_outcome_unknown_not_replayed() {
        let server = MockServer::start().await;
        let redirect_target = format!("{}/redirected-favorite-album", server.uri());
        Mock::given(method("DELETE"))
            .and(path("/v2/userCollectionAlbums/me/relationships/items"))
            .and(bearer_token("test-token"))
            .and(query_param("countryCode", "US"))
            .respond_with(ResponseTemplate::new(308).insert_header("Location", redirect_target))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("DELETE"))
            .and(path("/redirected-favorite-album"))
            .respond_with(ResponseTemplate::new(403))
            .mount(&server)
            .await;

        let (client, _rx) = test_client(&server);
        let err = client
            .set_favorite_album(202, false)
            .await
            .expect_err("a 308 redirect on favorite album must not be followed");

        match err {
            ApiError::Transport(message) => {
                assert!(
                    message.contains("set_favorite_album: outcome unknown"),
                    "{message}"
                );
                assert!(
                    message.contains("refresh favorites/albums before retrying"),
                    "{message}"
                );
                assert!(message.contains("308"), "status missing: {message}");
                assert!(message.contains("not replayed"), "{message}");
                assert!(message.contains("redirect"), "{message}");
            }
            other => panic!("expected Transport outcome-unknown error, got {other:?}"),
        }
        assert_eq!(
            requests_to(&server, "/v2/userCollectionAlbums/me/relationships/items")
                .await
                .len(),
            1
        );
        assert!(
            requests_to(&server, "/redirected-favorite-album")
                .await
                .is_empty()
        );
        assert!(requests_to(&server, "/oauth2/token").await.is_empty());
    }

    #[tokio::test]
    async fn favorite_tracks_collection_accumulates_membership_and_rows_across_pages() {
        const PAGE_1: &str = r#"{
          "data": { "relationships": { "items": { "data": [
            { "id": "101", "type": "tracks", "meta": { "addedAt": "2026-01-02T00:00:00Z" } },
            { "id": "102", "type": "tracks", "meta": { "addedAt": "2026-01-01T00:00:00Z" } }
          ] } } },
          "links": { "meta": { "nextCursor": "cursor-2" } },
          "included": [
            { "id": "101", "type": "tracks", "attributes": { "title": "Page One", "duration": "PT1M" } }
          ]
        }"#;
        const PAGE_2: &str = r#"{
          "data": { "relationships": { "items": { "data": [
            { "id": "201", "type": "tracks" },
            { "id": "202", "type": "tracks" }
          ] } } },
          "included": [
            { "id": "201", "type": "tracks", "attributes": { "title": "Page Two", "duration": "PT2M" } }
          ]
        }"#;
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/v2/userCollectionTracks/me"))
            .and(query_param_is_missing("page[cursor]"))
            .respond_with(ResponseTemplate::new(200).set_body_json(fixture(PAGE_1)))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/v2/userCollectionTracks/me"))
            .and(query_param("page[cursor]", "cursor-2"))
            .respond_with(ResponseTemplate::new(200).set_body_json(fixture(PAGE_2)))
            .expect(1)
            .mount(&server)
            .await;

        let (client, _rx) = test_client(&server);
        let favorites = client
            .get_favorite_tracks_collection()
            .await
            .expect("favorite track collection should accumulate pages");

        assert_eq!(
            favorites
                .tracks
                .iter()
                .map(|track| track.id)
                .collect::<Vec<_>>(),
            vec![101, 201],
            "only renderable rows are returned"
        );
        assert_eq!(
            favorites.member_ids,
            std::collections::HashSet::from([101, 102, 201, 202]),
            "membership accumulates missing-included relationship ids across pages"
        );
    }

    #[test]
    fn favorite_tracks_resolve_album_covers_from_included_albums_and_artworks() {
        let (favorites, _) = parse_favorite_tracks_page(&serde_json::json!({
            "data": [{"id": "1", "type": "tracks", "meta": {"addedAt": "2026-01-01T00:00:00Z"}}],
            "included": [
                {"id": "1", "type": "tracks", "attributes": {"title": "Liked", "duration": "PT1M"},
                 "relationships": {
                     "artists": {"data": [{"id": "7", "type": "artists"}]},
                     "albums": {"data": [{"id": "55", "type": "albums"}]}
                 }},
                {"id": "7", "type": "artists", "attributes": {"name": "Band"}},
                {"id": "55", "type": "albums", "attributes": {"title": "Album"},
                 "relationships": {"coverArt": {"data": [{"id": "art", "type": "artworks"}]}}},
                {"id": "art", "type": "artworks", "attributes": {"mediaType": "IMAGE", "files": [
                    {"href": "https://resources.tidal.com/images/liked-55/320x320.jpg", "meta": {"width": 320, "height": 320}}
                ]}}
            ]
        }));
        assert_eq!(
            favorites.tracks[0].cover(),
            Some("https://resources.tidal.com/images/liked-55/320x320.jpg")
        );
    }
}
