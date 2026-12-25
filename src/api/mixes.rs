//! Daily, discovery and new-release mixes shown on the Home tab, plus the
//! tracks of a single mix.

use std::collections::HashMap;

use serde_json::Value;

use super::playlists::parse_playlist_page;
use super::*;

/// Builds a mix [`Playlist`] from a `playlists` object out of `included`.
/// Mix playlists carry no image attribute of their own: the cover comes from
/// the `coverArt` relationship resolved against `artwork_map`.
fn mix_from_playlist(
    playlist_obj: &Value,
    artwork_map: &HashMap<String, Value>,
) -> Option<Playlist> {
    let id = playlist_obj.get("id").and_then(Value::as_str)?;
    let empty = serde_json::Map::new();
    let attrs = playlist_obj
        .get("attributes")
        .and_then(Value::as_object)
        .unwrap_or(&empty);
    Some(Playlist {
        uuid: id.to_owned(),
        title: attrs
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned(),
        number_of_tracks: playlist_track_count(attrs),
        description: attrs
            .get("description")
            .and_then(Value::as_str)
            .map(str::to_owned),
        cover: resolve_cover_art(playlist_obj, artwork_map),
        added_at: None,
        playlist_type: attrs
            .get("playlistType")
            .and_then(Value::as_str)
            .map(str::to_owned),
    })
}

/// Returns the collection item refs in server order: the documented collection
/// envelope (`data.relationships.items.data`) first, then the flat `data` array.
fn mix_item_refs(resp: &Value) -> Vec<&Value> {
    resp.get("data")
        .and_then(|data| {
            data.pointer("/relationships/items/data")
                .and_then(Value::as_array)
                .or_else(|| data.as_array())
        })
        .map(|refs| refs.iter().collect())
        .unwrap_or_default()
}

/// One strict total-order key for the fallback: numbered titles first (by
/// number), then unnumbered titles, with title and id as tie-breakers.
fn mix_sort_key(mix: &Playlist) -> (u8, u32, &str, &str) {
    let trailing_number = mix
        .title
        .split_whitespace()
        .last()
        .and_then(|word| word.parse::<u32>().ok());
    match trailing_number {
        Some(number) => (0, number, mix.title.as_str(), mix.uuid.as_str()),
        None => (1, 0, mix.title.as_str(), mix.uuid.as_str()),
    }
}

/// `data` carries the order and `included` the objects. Falls back to every
/// included playlist (sorted by [`mix_sort_key`]) only when the response has no
/// item references at all.
fn parse_mixes(resp: &Value) -> Vec<Playlist> {
    let playlist_map = build_included_map(resp, "playlists");
    let artwork_map = build_included_map(resp, "artworks");
    let item_refs = mix_item_refs(resp);
    let mut playlists: Vec<Playlist> = item_refs
        .iter()
        .filter_map(|item_ref| item_ref.get("id").and_then(Value::as_str))
        .filter_map(|id| playlist_map.get(id))
        .filter_map(|obj| mix_from_playlist(obj, &artwork_map))
        .collect();
    if item_refs.is_empty() {
        playlists = playlist_map
            .values()
            .filter_map(|obj| mix_from_playlist(obj, &artwork_map))
            .collect();
        playlists.sort_by(|a, b| mix_sort_key(a).cmp(&mix_sort_key(b)));
    }
    playlists
}

impl ApiClient {
    async fn get_mixes(&self, endpoint: &str) -> Result<Vec<Playlist>, ApiError> {
        let resp: Value = self
            .get_openapi(
                endpoint,
                &[
                    ("locale", "en-US".to_owned()),
                    ("include", "items,items.coverArt".to_owned()),
                ],
            )
            .await?;
        Ok(parse_mixes(&resp))
    }

    pub async fn get_daily_mixes(&self) -> Result<Vec<Playlist>, ApiError> {
        self.get_mixes("/userDailyMixes/me").await
    }

    pub async fn get_discovery_mixes(&self) -> Result<Vec<Playlist>, ApiError> {
        self.get_mixes("/userDiscoveryMixes/me").await
    }

    pub async fn get_new_release_mixes(&self) -> Result<Vec<Playlist>, ApiError> {
        self.get_mixes("/userNewReleaseMixes/me").await
    }

    pub async fn get_mix_tracks(&self, mix_id: &str) -> Result<PlaylistPage, ApiError> {
        let resp: Value = self
            .get_openapi(
                &format!("/playlists/{mix_id}"),
                &[(
                    "include",
                    "items.artists,items.albums.coverArt,coverArt".to_owned(),
                )],
            )
            .await?;
        Ok(parse_playlist_page(&resp, Some(mix_id)))
    }
}

#[cfg(test)]
mod tests {
    use crate::api::test_support::*;
    use wiremock::matchers::{method, path, query_param};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    /// Shape taken from a live `/userNewReleaseMixes/me?include=items,items.coverArt`
    /// response: playlist objects carry no image attribute, the cover is only
    /// reachable through the `coverArt` relationship.
    const MIXES_TWO: &str = r#"{
      "data": [
        { "id": "0113f754", "type": "playlists" },
        { "id": "d1scover1", "type": "playlists" }
      ],
      "included": [
        {
          "id": "0113f754",
          "type": "playlists",
          "attributes": { "name": "My New Arrivals", "numberOfTrackItems": 30, "numberOfItems": 31, "playlistType": "EDITORIAL" },
          "relationships": {
            "coverArt": { "data": [{ "id": "86EFpfvW", "type": "artworks" }] }
          }
        },
        {
          "id": "d1scover1",
          "type": "playlists",
          "attributes": { "name": "Discovery Mix 2", "numberOfItems": 25, "playlistType": "MIX" }
        },
        {
          "id": "86EFpfvW",
          "type": "artworks",
          "attributes": {
            "mediaType": "IMAGE",
            "files": [
              {"href": "https://images.tidal.com/COVER-160", "meta": {"width": 160, "height": 160}},
              {"href": "https://images.tidal.com/COVER-320", "meta": {"width": 320, "height": 320}},
              {"href": "https://images.tidal.com/COVER-1080", "meta": {"width": 1080, "height": 1080}}
            ]
          }
        }
      ]
    }"#;

    const MIXES_ONE: &str = r#"{
      "data": [ { "id": "mix-1", "type": "playlists" } ],
      "included": [
        { "id": "mix-1", "type": "playlists",
          "attributes": { "name": "Daily Mix 1", "numberOfTracks": 20, "playlistType": "MIX" } }
      ]
    }"#;

    const MIX_TRACKS: &str = r#"{
      "data": {
        "id": "mix-123", "type": "playlists",
        "attributes": { "name": "Daily Mix 1", "numberOfItems": 2, "description": "Made for you" },
        "relationships": {
          "items": { "data": [
            { "id": "431291038", "type": "tracks", "meta": { "itemId": "item-1" } },
            { "id": "431291039", "type": "tracks", "meta": { "itemId": "item-2" } }
          ] },
          "coverArt": { "data": [ { "id": "art-mix", "type": "artworks" } ] }
        }
      },
      "included": [
        { "id": "431291038", "type": "tracks",
          "attributes": {
            "title": "Mix Opener", "duration": "PT3M1S", "mediaTags": ["LOSSLESS"],
            "trackNumber": 1, "album": { "title": "Mix Album" }
          },
          "relationships": {
            "artists": { "data": [ { "id": "77", "type": "artists" } ] },
            "albums": { "data": [ { "id": "555", "type": "albums" } ] }
          } },
        { "id": "431291039", "type": "tracks",
          "attributes": {
            "title": "Mix Closer", "duration": "PT4M2S", "mediaTags": ["HIRES_LOSSLESS"],
            "trackNumber": 2, "album": { "title": "Mix Album" }
          },
          "relationships": {
            "artists": { "data": [ { "id": "77", "type": "artists" } ] },
            "albums": { "data": [ { "id": "555", "type": "albums" } ] }
          } },
        { "id": "77", "type": "artists", "attributes": { "name": "Travis" } },
        { "id": "art-mix", "type": "artworks", "attributes": {
          "mediaType": "IMAGE",
          "files": [{ "href": "https://resources.tidal.com/images/mix-123/320x320.jpg",
                      "meta": { "width": 320, "height": 320 } }] } }
      ]
    }"#;

    #[tokio::test]
    async fn daily_discovery_and_new_release_mixes_parse() {
        let server = MockServer::start().await;
        for (endpoint, body) in [
            ("/v2/userDailyMixes/me", MIXES_TWO),
            ("/v2/userDiscoveryMixes/me", MIXES_ONE),
            ("/v2/userNewReleaseMixes/me", MIXES_ONE),
        ] {
            Mock::given(method("GET"))
                .and(path(endpoint))
                .and(query_param("countryCode", "US"))
                .and(query_param("locale", "en-US"))
                .and(query_param("include", "items,items.coverArt"))
                .respond_with(ResponseTemplate::new(200).set_body_json(fixture(body)))
                .expect(1)
                .mount(&server)
                .await;
        }

        let (client, _rx) = test_client(&server);

        let daily = client.get_daily_mixes().await.expect("daily mixes");
        assert_eq!(daily.len(), 2);
        assert_eq!(daily[0].uuid, "0113f754");
        assert_eq!(daily[0].title, "My New Arrivals");
        assert_eq!(
            daily[0].number_of_tracks,
            Some(30),
            "numberOfTrackItems wins over numberOfItems (which counts videos)"
        );
        assert_eq!(daily[0].playlist_type.as_deref(), Some("EDITORIAL"));
        assert_eq!(
            daily[0].cover.as_deref(),
            Some("https://images.tidal.com/COVER-320")
        );
        assert_eq!(daily[0].added_at, None);
        assert_eq!(daily[0].description, None);
        assert_eq!(daily[1].uuid, "d1scover1");
        assert_eq!(daily[1].title, "Discovery Mix 2");
        assert_eq!(daily[1].number_of_tracks, Some(25));
        assert_eq!(daily[1].cover, None);
        assert_eq!(daily[1].playlist_type.as_deref(), Some("MIX"));

        let discovery = client.get_discovery_mixes().await.expect("discovery mixes");
        assert_eq!(discovery.len(), 1);
        assert_eq!(discovery[0].uuid, "mix-1");
        assert_eq!(discovery[0].title, "Daily Mix 1");
        assert_eq!(discovery[0].number_of_tracks, Some(20));
        assert_eq!(discovery[0].playlist_type.as_deref(), Some("MIX"));

        let new_releases = client
            .get_new_release_mixes()
            .await
            .expect("new release mixes");
        assert_eq!(new_releases.len(), 1);
        assert_eq!(new_releases[0].title, "Daily Mix 1");

        assert_eq!(
            requests_to(&server, "/v2/userDailyMixes/me").await[0]
                .url
                .path(),
            "/v2/userDailyMixes/me"
        );
        assert_eq!(
            requests_to(&server, "/v2/userDiscoveryMixes/me")
                .await
                .len(),
            1
        );
        assert_eq!(
            requests_to(&server, "/v2/userNewReleaseMixes/me")
                .await
                .len(),
            1
        );
    }

    #[tokio::test]
    async fn mixes_fall_back_to_included_sorted_by_trailing_number() {
        let server = MockServer::start().await;
        const FALLBACK: &str = r#"{
          "data": [],
          "included": [
            { "id": "m10", "type": "playlists", "attributes": { "name": "Daily Mix 10" } },
            { "id": "m2", "type": "playlists", "attributes": { "name": "Daily Mix 2" } },
            { "id": "m1", "type": "playlists", "attributes": { "name": "Daily Mix 1" } }
          ]
        }"#;
        Mock::given(method("GET"))
            .and(path("/v2/userDiscoveryMixes/me"))
            .respond_with(ResponseTemplate::new(200).set_body_json(fixture(FALLBACK)))
            .expect(1)
            .mount(&server)
            .await;

        let (client, _rx) = test_client(&server);
        let mixes = client.get_discovery_mixes().await.expect("mixes fallback");
        assert_eq!(
            mixes
                .iter()
                .map(|mix| mix.title.as_str())
                .collect::<Vec<_>>(),
            ["Daily Mix 1", "Daily Mix 2", "Daily Mix 10"]
        );
    }

    #[tokio::test]
    async fn mixes_follow_collection_items_relationship_order() {
        let server = MockServer::start().await;
        const RELATIONSHIP_SHAPE: &str = r#"{
          "data": {
            "id": "me", "type": "userDailyMixes",
            "relationships": { "items": { "data": [
              { "id": "m2", "type": "playlists" },
              { "id": "m1", "type": "playlists" }
            ] } }
          },
          "included": [
            { "id": "m1", "type": "playlists", "attributes": { "name": "Daily Mix 1", "numberOfItems": 20, "playlistType": "MIX" } },
            { "id": "m2", "type": "playlists", "attributes": { "name": "Daily Mix 2", "numberOfItems": 20, "playlistType": "MIX" } }
          ]
        }"#;
        Mock::given(method("GET"))
            .and(path("/v2/userDailyMixes/me"))
            .respond_with(ResponseTemplate::new(200).set_body_json(fixture(RELATIONSHIP_SHAPE)))
            .expect(1)
            .mount(&server)
            .await;

        let (client, _rx) = test_client(&server);
        let mixes = client.get_daily_mixes().await.expect("daily mixes");
        assert_eq!(
            mixes
                .iter()
                .map(|mix| mix.uuid.as_str())
                .collect::<Vec<_>>(),
            ["m2", "m1"],
            "collection items relationship order wins over the sorted fallback"
        );
    }

    #[tokio::test]
    async fn mixes_fallback_sort_is_a_total_order() {
        let server = MockServer::start().await;
        const FALLBACK: &str = r#"{
          "data": [],
          "included": [
            { "id": "mlive", "type": "playlists", "attributes": { "name": "Mix 10 Live" } },
            { "id": "m10", "type": "playlists", "attributes": { "name": "Mix 10" } },
            { "id": "mb", "type": "playlists", "attributes": { "name": "Daily Mix 1" } },
            { "id": "m2", "type": "playlists", "attributes": { "name": "Mix 2" } },
            { "id": "malpha", "type": "playlists", "attributes": { "name": "Alpha Mix" } },
            { "id": "ma", "type": "playlists", "attributes": { "name": "Daily Mix 1" } }
          ]
        }"#;
        Mock::given(method("GET"))
            .and(path("/v2/userDiscoveryMixes/me"))
            .respond_with(ResponseTemplate::new(200).set_body_json(fixture(FALLBACK)))
            .expect(1)
            .mount(&server)
            .await;

        let (client, _rx) = test_client(&server);
        let mixes = client.get_discovery_mixes().await.expect("mixes fallback");
        assert_eq!(
            mixes
                .iter()
                .map(|mix| mix.uuid.as_str())
                .collect::<Vec<_>>(),
            ["ma", "mb", "m2", "m10", "malpha", "mlive"],
            "numbered mixes sort numerically first, then unnumbered by title, with id tie-break"
        );
    }

    #[tokio::test]
    async fn mix_tracks_parse_as_playlist_page() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/v2/playlists/mix-123"))
            .and(query_param("countryCode", "US"))
            .and(query_param(
                "include",
                "items.artists,items.albums.coverArt,coverArt",
            ))
            .respond_with(ResponseTemplate::new(200).set_body_json(fixture(MIX_TRACKS)))
            .expect(1)
            .mount(&server)
            .await;

        let (client, _rx) = test_client(&server);
        let page = client
            .get_mix_tracks("mix-123")
            .await
            .expect("mix tracks should parse as a playlist page");

        assert_eq!(page.total, 2);
        assert_eq!(page.next, None);
        assert_eq!(page.description.as_deref(), Some("Made for you"));
        assert_eq!(
            page.cover.as_deref(),
            Some("https://resources.tidal.com/images/mix-123/320x320.jpg")
        );
        assert_eq!(page.tracks.len(), 2);
        assert_eq!(page.tracks[0].id, 431291038);
        assert_eq!(page.tracks[0].title, "Mix Opener");
        assert_eq!(page.tracks[0].duration, 181);
        assert_eq!(page.tracks[0].playlist_item_id.as_deref(), Some("item-1"));
        assert_eq!(page.tracks[0].artist_names(), "Travis");
        assert_eq!(page.tracks[0].album_id(), Some(555));
        assert_eq!(page.tracks[0].album_title(), "Mix Album");
        assert_eq!(page.tracks[0].quality_badge(), Some("HI-FI"));
        assert_eq!(page.tracks[0].track_number, Some(1));
        assert_eq!(page.tracks[1].title, "Mix Closer");
        assert_eq!(page.tracks[1].duration, 242);
        assert_eq!(page.tracks[1].playlist_item_id.as_deref(), Some("item-2"));
        assert_eq!(page.tracks[1].quality_badge(), Some("MAX"));

        let requests = requests_to(&server, "/v2/playlists/mix-123").await;
        assert_eq!(requests.len(), 1);
        assert_eq!(
            query_pairs(&requests[0]),
            vec![
                ("countryCode".to_owned(), "US".to_owned()),
                (
                    "include".to_owned(),
                    "items.artists,items.albums.coverArt,coverArt".to_owned()
                ),
            ]
        );
    }
}
