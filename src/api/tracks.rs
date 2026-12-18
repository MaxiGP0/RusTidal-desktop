//! Track detail, lyrics and the favourite-tracks collection.
//!
//! Endpoint shapes and JSON:API parsing rules are ported from Riptide's
//! `src/api/client/tracks.rs` and adapted to our [`ApiClient`] core helpers.

use serde_json::Value;

use super::*;

/// Parses one page of `/userCollectionTracks/me` (or a relationship page of
/// the same collection). Handles both the collection envelope
/// (`data.relationships.items.data`) and the flat relationship shape
/// (`data` as an array).
fn parse_favorite_tracks_page(resp: &Value) -> (Vec<Track>, Option<NextPage>) {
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
    for item_ref in refs {
        let Some(id) = item_ref.get("id").and_then(Value::as_str) else {
            continue;
        };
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
    (tracks, parse_next_page(resp, Some("items")))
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

impl ApiClient {
    pub async fn get_favorite_tracks(&self) -> Result<Vec<Track>, ApiError> {
        let params = [
            ("locale", "en-US".to_owned()),
            ("include", "items,items.artists".to_owned()),
        ];
        self.fetch_openapi_all(
            "/userCollectionTracks/me",
            &params,
            Some("items,items.artists"),
            parse_favorite_tracks_page,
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

    pub async fn set_favorite_track(&self, track_id: u64, favorite: bool) -> Result<(), ApiError> {
        let body = serde_json::json!({"data": [{"id": track_id.to_string(), "type": "tracks"}]});
        let path = "/userCollectionTracks/me/relationships/items";
        if favorite {
            self.post_openapi_json(path, &body).await?;
            tracing::debug!(track_id, "favorited track");
        } else {
            self.delete_openapi_json(path, &body).await?;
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
    use wiremock::matchers::{
        bearer_token, body_json, method, path, query_param, query_param_is_missing,
    };
    use wiremock::{Mock, MockServer, ResponseTemplate};

    /// Trimmed capture of `GET /userCollectionTracks/me?include=items,items.artists`.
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
            .and(query_param("include", "items,items.artists"))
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
                ("include".to_owned(), "items,items.artists".to_owned()),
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
            .and(query_param("include", "items,items.artists"))
            .and(query_param_is_missing("page[cursor]"))
            .respond_with(ResponseTemplate::new(200).set_body_json(fixture(FAVORITE_TRACKS_PAGE_1)))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/v2/userCollectionTracks/me"))
            .and(query_param("countryCode", "US"))
            .and(query_param("locale", "en-US"))
            .and(query_param("include", "items,items.artists"))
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
        let (tracks, next) = parse_favorite_tracks_page(&resp);
        assert!(next.is_none());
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

        // included: null and missing relationships do not panic.
        let null_included = json!({
            "data": { "relationships": { "items": { "data": [
                { "id": "1", "type": "tracks" }
            ] } } },
            "included": null
        });
        let (tracks, next) = parse_favorite_tracks_page(&null_included);
        assert!(tracks.is_empty());
        assert!(next.is_none());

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

        let (tracks, next) = parse_favorite_tracks_page(&json!({}));
        assert!(tracks.is_empty());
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
}
