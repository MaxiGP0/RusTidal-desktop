//! Track and artist radio: server-generated stations seeded from one item.

use serde_json::Value;

use super::*;

/// Parses a radio response: the station is a playlist (in `included`, or
/// directly in `data` when the endpoint returns it as the primary resource)
/// whose `relationships.items.data` lists the tracks in play order.
fn parse_radio_response(resp: &Value) -> Vec<Track> {
    let included = resp.get("included").and_then(Value::as_array);
    let playlist_obj = included.and_then(|items| {
        items
            .iter()
            .find(|item| item.get("type").and_then(Value::as_str) == Some("playlists"))
    });
    let refs: Vec<&Value> = playlist_obj
        .and_then(|playlist| {
            playlist
                .pointer("/relationships/items/data")
                .and_then(Value::as_array)
        })
        .or_else(|| {
            resp.get("data")
                .filter(|data| data.is_object())
                .and_then(|data| {
                    data.pointer("/relationships/items/data")
                        .and_then(Value::as_array)
                })
        })
        .map(|refs| refs.iter().collect())
        .unwrap_or_default();
    let track_map = build_included_map(resp, "tracks");
    let artist_map = build_artist_map(resp);
    let album_map = build_included_map(resp, "albums");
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
        if let Some(album) = track.album.as_mut()
            && album.title.is_empty()
            && let Some(album_obj) = album_map.get(&album.id.to_string())
            && let Some(title) = album_obj
                .pointer("/attributes/title")
                .and_then(Value::as_str)
        {
            album.title = title.to_owned();
        }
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
                        "radio.items.albums,radio.items.artists".to_owned(),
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
                "radio.items.albums,radio.items.artists",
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
                "radio.items.albums,radio.items.artists",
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
                    "radio.items.albums,radio.items.artists".to_owned()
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
                    "radio.items.albums,radio.items.artists".to_owned()
                ),
            ]
        );

        // Tolerant of missing/null included.
        assert!(parse_radio_response(&json!({"included": null})).is_empty());
        assert!(parse_radio_response(&json!({})).is_empty());
    }
}
