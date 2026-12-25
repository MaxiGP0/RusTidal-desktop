//! Track and artist radio: server-generated stations seeded from one item.

use serde_json::Value;

use super::*;

/// Resolves the radio station playlist and returns its item refs.
///
/// The station is either the playlist object in `data` itself (direct case) or
/// the included playlist matching the primary reference in `data` (a playlist
/// reference object or an array of references) by both type and id, never by
/// its position in `included`. Falls back to the first included playlist only
/// when `data` carries no usable primary reference.
fn radio_playlist_refs(resp: &Value) -> Vec<&Value> {
    let included = resp.get("included").and_then(Value::as_array);
    let data = resp.get("data");
    let direct_playlist = data.filter(|data| {
        data.is_object()
            && is_resource_type(data, "playlists")
            && data
                .pointer("/relationships/items/data")
                .and_then(Value::as_array)
                .is_some()
    });
    let primary_id = data.and_then(|data| {
        if let Some(refs) = data.as_array() {
            refs.iter().find_map(|reference| {
                if is_resource_type(reference, "playlists") {
                    reference.get("id").and_then(Value::as_str)
                } else {
                    None
                }
            })
        } else if is_resource_type(data, "playlists") {
            data.get("id").and_then(Value::as_str)
        } else {
            None
        }
    });
    let included_playlist = included.and_then(|items| match primary_id {
        Some(id) => items.iter().find(|item| {
            is_resource_type(item, "playlists")
                && item.get("id").and_then(Value::as_str) == Some(id)
        }),
        None => items
            .iter()
            .find(|item| is_resource_type(item, "playlists")),
    });
    let playlist_obj = direct_playlist.or(included_playlist);
    playlist_obj
        .and_then(|playlist| {
            playlist
                .pointer("/relationships/items/data")
                .and_then(Value::as_array)
        })
        .or_else(|| {
            data.filter(|data| data.is_object()).and_then(|data| {
                data.pointer("/relationships/items/data")
                    .and_then(Value::as_array)
            })
        })
        .map(|refs| refs.iter().collect())
        .unwrap_or_default()
}

/// Parses a radio response: the station playlist's `relationships.items.data`
/// lists the tracks in play order.
fn parse_radio_response(resp: &Value) -> Vec<Track> {
    let refs = radio_playlist_refs(resp);
    let track_map = build_included_map(resp, "tracks");
    let artist_map = build_artist_map(resp);
    let album_map = build_included_map(resp, "albums");
    let artwork_map = build_included_map(resp, "artworks");
    let mut tracks = Vec::new();
    for item_ref in refs {
        if !is_resource_type(item_ref, "tracks") {
            continue;
        }
        let Some(id) = item_ref.get("id").and_then(Value::as_str) else {
            continue;
        };
        let Some(track_obj) = track_map.get(id) else {
            continue;
        };
        let Some(mut track) = build_track(id, track_obj, &artist_map) else {
            continue;
        };
        fill_track_album_metadata(&mut track, &album_map, &artwork_map);
        tracks.push(track);
    }
    tracks
}

impl ApiClient {
    async fn fetch_radio(&self, path: &str) -> Result<Vec<Track>, ApiError> {
        let resp: Value = self
            .get_openapi(
                path,
                &[
                    ("locale", "en-US".to_owned()),
                    (
                        "include",
                        "radio.items.albums.coverArt,radio.items.artists".to_owned(),
                    ),
                ],
            )
            .await?;
        Ok(parse_radio_response(&resp))
    }

    pub async fn get_track_radio(&self, track_id: u64) -> Result<Vec<Track>, ApiError> {
        self.fetch_radio(&format!("/tracks/{track_id}/relationships/radio"))
            .await
    }

    pub async fn get_artist_radio(&self, artist_id: u64) -> Result<Vec<Track>, ApiError> {
        self.fetch_radio(&format!("/artists/{artist_id}/relationships/radio"))
            .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::test_support::*;
    use serde_json::json;
    use wiremock::matchers::{method, path, query_param};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    const TRACK_RADIO: &str = r#"{
      "data": { "id": "radio-track-123", "type": "playlists" },
      "included": [
        { "id": "radio-track-123", "type": "playlists",
          "relationships": { "items": { "data": [
            { "id": "431291038", "type": "videos" },
            { "id": "431291038", "type": "tracks" },
            { "id": "431291039", "type": "tracks" }
          ] } } },
        { "id": "431291038", "type": "tracks",
          "attributes": {
            "title": "One More Time", "duration": "PT5M20S",
            "mediaTags": ["HIRES_LOSSLESS", "LOSSLESS"],
            "trackNumber": 1, "discNumber": 1,
            "album": { "title": "Discovery" }
          },
          "relationships": {
            "artists": { "data": [ { "id": "8847", "type": "artists" } ] },
            "albums": { "data": [ { "id": "55", "type": "albums" } ] }
          } },
        { "id": "431291039", "type": "tracks",
          "attributes": {
            "title": "Aerodynamic", "duration": "PT3M27S",
            "mediaTags": ["LOSSLESS"], "trackNumber": 2,
            "album": { "title": "Discovery" }
          },
          "relationships": {
            "artists": { "data": [ { "id": "8847", "type": "artists" } ] },
            "albums": { "data": [ { "id": "55", "type": "albums" } ] }
          } },
        { "id": "8847", "type": "artists", "attributes": { "name": "Daft Punk" } }
      ]
    }"#;

    const ARTIST_RADIO: &str = r#"{
      "data": { "id": "radio-artist-77", "type": "playlists" },
      "included": [
        { "id": "radio-artist-77", "type": "playlists",
          "relationships": { "items": { "data": [
            { "id": "555", "type": "tracks" }
          ] } } },
        { "id": "555", "type": "tracks",
          "attributes": {
            "title": "Artist Radio Track", "duration": "PT4M",
            "mediaTags": ["LOSSLESS"], "trackNumber": 3,
            "album": { "title": "Radio Album" }
          },
          "relationships": {
            "artists": { "data": [ { "id": "999", "type": "artists" } ] },
            "albums": { "data": [ { "id": "88", "type": "albums" } ] }
          } },
        { "id": "999", "type": "artists", "attributes": { "name": "Radio Artist" } }
      ]
    }"#;

    #[tokio::test]
    async fn track_and_artist_radio_parse_tracks() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/v2/tracks/123/relationships/radio"))
            .and(query_param("countryCode", "US"))
            .and(query_param("locale", "en-US"))
            .and(query_param(
                "include",
                "radio.items.albums.coverArt,radio.items.artists",
            ))
            .respond_with(ResponseTemplate::new(200).set_body_json(fixture(TRACK_RADIO)))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/v2/artists/77/relationships/radio"))
            .and(query_param("countryCode", "US"))
            .and(query_param("locale", "en-US"))
            .and(query_param(
                "include",
                "radio.items.albums.coverArt,radio.items.artists",
            ))
            .respond_with(ResponseTemplate::new(200).set_body_json(fixture(ARTIST_RADIO)))
            .expect(1)
            .mount(&server)
            .await;

        let (client, _rx) = test_client(&server);

        let tracks = client
            .get_track_radio(123)
            .await
            .expect("track radio should parse");
        assert_eq!(tracks.len(), 2);
        assert_eq!(tracks[0].id, 431291038);
        assert_eq!(tracks[0].title, "One More Time");
        assert_eq!(tracks[0].duration, 320);
        assert_eq!(tracks[0].artist_names(), "Daft Punk");
        assert_eq!(tracks[0].artists[0].id, Some(8847));
        assert_eq!(tracks[0].album_id(), Some(55));
        assert_eq!(tracks[0].album_title(), "Discovery");
        assert_eq!(tracks[0].quality_badge(), Some("MAX"));
        assert_eq!(tracks[0].track_number, Some(1));
        assert_eq!(tracks[0].disc_number, Some(1));
        assert_eq!(tracks[1].id, 431291039);
        assert_eq!(tracks[1].title, "Aerodynamic");
        assert_eq!(tracks[1].duration, 207);
        assert_eq!(tracks[1].quality_badge(), Some("HI-FI"));

        let artist_tracks = client
            .get_artist_radio(77)
            .await
            .expect("artist radio should parse");
        assert_eq!(artist_tracks.len(), 1);
        assert_eq!(artist_tracks[0].id, 555);
        assert_eq!(artist_tracks[0].title, "Artist Radio Track");
        assert_eq!(artist_tracks[0].duration, 240);
        assert_eq!(artist_tracks[0].artist_names(), "Radio Artist");
        assert_eq!(artist_tracks[0].album_id(), Some(88));
        assert_eq!(artist_tracks[0].album_title(), "Radio Album");
        assert_eq!(artist_tracks[0].track_number, Some(3));

        let track_requests = requests_to(&server, "/v2/tracks/123/relationships/radio").await;
        assert_eq!(track_requests.len(), 1);
        assert_eq!(
            query_pairs(&track_requests[0]),
            vec![
                ("countryCode".to_owned(), "US".to_owned()),
                ("locale".to_owned(), "en-US".to_owned()),
                (
                    "include".to_owned(),
                    "radio.items.albums.coverArt,radio.items.artists".to_owned()
                ),
            ]
        );
        let artist_requests = requests_to(&server, "/v2/artists/77/relationships/radio").await;
        assert_eq!(artist_requests.len(), 1);
        assert_eq!(
            query_pairs(&artist_requests[0]),
            vec![
                ("countryCode".to_owned(), "US".to_owned()),
                ("locale".to_owned(), "en-US".to_owned()),
                (
                    "include".to_owned(),
                    "radio.items.albums.coverArt,radio.items.artists".to_owned()
                ),
            ]
        );

        // Tolerant of missing/null included.
        assert!(parse_radio_response(&json!({"included": null})).is_empty());
        assert!(parse_radio_response(&json!({})).is_empty());
    }

    #[test]
    fn radio_resolves_playlist_from_primary_reference_by_type_and_id() {
        let referenced = json!({
            "data": [ { "id": "station-a", "type": "playlists" } ],
            "included": [
                { "id": "station-b", "type": "playlists",
                  "relationships": { "items": { "data": [
                      { "id": "2", "type": "tracks" }
                  ] } } },
                { "id": "station-a", "type": "playlists",
                  "relationships": { "items": { "data": [
                      { "id": "1", "type": "tracks" }
                  ] } } },
                { "id": "1", "type": "tracks",
                  "attributes": { "title": "Right Station", "duration": "PT1M" } },
                { "id": "2", "type": "tracks",
                  "attributes": { "title": "Wrong Station", "duration": "PT1M" } }
            ]
        });
        let tracks = parse_radio_response(&referenced);
        assert_eq!(tracks.len(), 1);
        assert_eq!(
            tracks[0].title, "Right Station",
            "the playlist matching the primary reference id wins over included order"
        );

        // Direct playlist-object case: data itself is the station playlist.
        let direct = json!({
            "data": {
                "id": "station-direct", "type": "playlists",
                "relationships": { "items": { "data": [
                    { "id": "3", "type": "tracks" }
                ] } }
            },
            "included": [
                { "id": "station-other", "type": "playlists",
                  "relationships": { "items": { "data": [
                      { "id": "4", "type": "tracks" }
                  ] } } },
                { "id": "3", "type": "tracks",
                  "attributes": { "title": "Direct Station Track", "duration": "PT2M" } },
                { "id": "4", "type": "tracks",
                  "attributes": { "title": "Other Playlist Track", "duration": "PT2M" } }
            ]
        });
        let direct_tracks = parse_radio_response(&direct);
        assert_eq!(direct_tracks.len(), 1);
        assert_eq!(direct_tracks[0].title, "Direct Station Track");
    }

    #[test]
    fn radio_tracks_resolve_album_covers_from_included_albums_and_artworks() {
        let resp = serde_json::json!({
            "data": {"id": "station", "type": "playlists",
                "relationships": {"items": {"data": [{"id": "1", "type": "tracks"}]}}},
            "included": [
                {"id": "1", "type": "tracks", "attributes": {"title": "Radio Track", "duration": "PT2M"},
                 "relationships": {
                     "artists": {"data": [{"id": "7", "type": "artists"}]},
                     "albums": {"data": [{"id": "55", "type": "albums"}]}
                 }},
                {"id": "7", "type": "artists", "attributes": {"name": "Band"}},
                {"id": "55", "type": "albums", "attributes": {"title": "Album"},
                 "relationships": {"coverArt": {"data": [{"id": "art", "type": "artworks"}]}}},
                {"id": "art", "type": "artworks", "attributes": {"mediaType": "IMAGE", "files": [
                    {"href": "https://resources.tidal.com/images/radio-55/320x320.jpg", "meta": {"width": 320, "height": 320}}
                ]}}
            ]
        });
        let tracks = parse_radio_response(&resp);
        assert_eq!(
            tracks[0].cover(),
            Some("https://resources.tidal.com/images/radio-55/320x320.jpg")
        );
    }
}
