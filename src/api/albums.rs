//! Album detail, album tracks and the saved-albums collection.

use serde_json::Value;

use super::*;

/// Parses one page of `/userCollectionAlbums/me/relationships/items`.
/// Relationship item ids are recorded as membership even when the included
/// album object is missing or unparseable.
fn parse_favorite_albums_page(resp: &Value) -> (FavoriteAlbums, Option<NextPage>) {
    let refs: Vec<&Value> = resp
        .get("data")
        .and_then(|data| {
            data.as_array().or_else(|| {
                data.pointer("/relationships/items/data")
                    .and_then(Value::as_array)
            })
        })
        .map(|refs| refs.iter().collect())
        .unwrap_or_default();
    let album_map = build_included_map(resp, "albums");
    let artist_map = build_artist_map(resp);
    let artwork_map = build_included_map(resp, "artworks");

    let mut albums = Vec::new();
    let mut member_ids = HashSet::new();
    for item_ref in refs {
        let Some(id) = item_ref.get("id").and_then(Value::as_str) else {
            continue;
        };
        if let Ok(member_id) = id.parse::<u64>() {
            member_ids.insert(member_id);
        }
        let Some(album_obj) = album_map.get(id) else {
            continue;
        };
        let Some(mut album) = build_album(Some(id), album_obj, &artist_map, &artwork_map) else {
            continue;
        };
        album.added_at = item_ref
            .pointer("/meta/addedAt")
            .and_then(Value::as_str)
            .map(str::to_owned);
        albums.push(album);
    }
    (
        FavoriteAlbums { albums, member_ids },
        parse_next_page(resp, Some("items")),
    )
}

/// Parses `GET /albums/{id}?include=coverArt,artists` into `(album, cover_url)`.
fn parse_album_details(resp: &Value, fallback_id: u64) -> (Album, Option<String>) {
    let data = resp.get("data").filter(|data| data.is_object());
    let album_id = data
        .and_then(|data| data.get("id"))
        .and_then(Value::as_str)
        .and_then(|raw| raw.parse::<u64>().ok())
        .unwrap_or(fallback_id);
    let artist_map = build_artist_map(resp);
    let artwork_map = build_included_map(resp, "artworks");
    let mut album = data
        .and_then(|data| build_album(Some(&album_id.to_string()), data, &artist_map, &artwork_map))
        .unwrap_or(Album {
            id: album_id,
            ..Album::default()
        });
    let cover_url = data
        .and_then(|data| resolve_cover_art(data, &artwork_map))
        .or_else(|| first_still_artwork_href(&artwork_map));
    album.cover = cover_url.clone();
    (album, cover_url)
}

/// Parses one page of `/albums/{id}/relationships/items`. The album id is
/// fixed to the requested album so every track links back to it.
fn parse_album_tracks_page(resp: &Value, album_id: u64) -> (Vec<Track>, Option<NextPage>) {
    let track_map = build_included_map(resp, "tracks");
    let artist_map = build_artist_map(resp);
    let album_map = build_included_map(resp, "albums");
    let artwork_map = build_included_map(resp, "artworks");
    let mut tracks = Vec::new();
    if let Some(refs) = resp.get("data").and_then(Value::as_array) {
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
            // Album item refs carry trackNumber/volumeNumber in `meta`; prefer
            // those over the included track's attributes and keep attributes as
            // the fallback.
            if let Some(track_number) = value_u32(item_ref.pointer("/meta/trackNumber")) {
                track.track_number = Some(track_number);
            }
            if let Some(volume_number) = value_u32(item_ref.pointer("/meta/volumeNumber"))
                .or_else(|| value_u32(item_ref.pointer("/meta/discNumber")))
            {
                track.disc_number = Some(volume_number);
            }
            let album_title = track
                .album
                .as_ref()
                .map(|album| album.title.clone())
                .filter(|title| !title.is_empty())
                .or_else(|| {
                    album_map
                        .get(&album_id.to_string())
                        .and_then(|album| album.pointer("/attributes/title"))
                        .and_then(Value::as_str)
                        .map(str::to_owned)
                })
                .unwrap_or_default();
            track.album = Some(Album {
                id: album_id,
                title: album_title,
                artist: track.artists.first().cloned(),
                ..Album::default()
            });
            fill_track_album_metadata(&mut track, &album_map, &artwork_map);
            tracks.push(track);
        }
    }
    (tracks, parse_next_page(resp, None))
}

const FAVORITE_ALBUM_GUIDANCE: (&str, &str) = (
    "set_favorite_album",
    "refresh favorites/albums before retrying",
);

impl ApiClient {
    #[cfg(test)]
    pub async fn get_favorite_albums(&self) -> Result<Vec<Album>, ApiError> {
        Ok(self.get_favorite_albums_collection().await?.albums)
    }

    /// Fetches favorite albums with both renderable rows and authoritative
    /// relationship membership ids across all pages.
    pub async fn get_favorite_albums_collection(&self) -> Result<FavoriteAlbums, ApiError> {
        let params = [
            ("locale", "en-US".to_owned()),
            ("sort", "-addedAt".to_owned()),
            ("include", "items.artists,items.coverArt".to_owned()),
        ];
        self.fetch_openapi_pages(
            "/userCollectionAlbums/me/relationships/items",
            &params,
            Some("items.artists,items.coverArt"),
            FavoriteAlbums::default(),
            |resp, acc| {
                let (mut page, next) = parse_favorite_albums_page(resp);
                acc.albums.append(&mut page.albums);
                acc.member_ids.extend(page.member_ids);
                next
            },
        )
        .await
    }

    pub async fn get_album(&self, album_id: u64) -> Result<(Album, Option<String>), ApiError> {
        let resp: Value = self
            .get_openapi(
                &format!("/albums/{album_id}"),
                &[("include", "coverArt,artists".to_owned())],
            )
            .await?;
        Ok(parse_album_details(&resp, album_id))
    }

    pub async fn get_album_tracks(&self, album_id: u64) -> Result<Vec<Track>, ApiError> {
        let params = [
            ("locale", "en-US".to_owned()),
            ("include", "items.albums.coverArt,items.artists".to_owned()),
        ];
        self.fetch_openapi_all(
            &format!("/albums/{album_id}/relationships/items"),
            &params,
            Some("items.albums.coverArt,items.artists"),
            |resp| parse_album_tracks_page(resp, album_id),
        )
        .await
    }

    /// Sets or clears the favorite state of an album.
    ///
    /// Outcome-unknown errors (lost/truncated response, a 3xx redirect that
    /// is not followed, or a 5xx/429 answer) mean the favorite change may
    /// already have been applied: callers must reconcile/reload the favorite
    /// albums collection before offering a retry instead of rolling back
    /// optimistic state (Task 12 UI does this). A definite pre-send connect
    /// failure stays plain [`ApiError::Transport`]; direct 4xx rejections
    /// stay ordinary [`ApiError::Api`] errors.
    pub async fn set_favorite_album(&self, album_id: u64, favorite: bool) -> Result<(), ApiError> {
        let body = serde_json::json!({"data": [{"id": album_id.to_string(), "type": "albums"}]});
        let path = "/userCollectionAlbums/me/relationships/items";
        let method = if favorite {
            Method::POST
        } else {
            Method::DELETE
        };
        self.send_mutation_raw(method, path, Some(&body), FAVORITE_ALBUM_GUIDANCE)
            .await?;
        if favorite {
            tracing::debug!(album_id, "favorited album");
        } else {
            tracing::debug!(album_id, "unfavorited album");
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use crate::api::test_support::*;
    use wiremock::matchers::{method, path, query_param, query_param_is_missing};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    const FAVORITE_ALBUMS_PAGE_1: &str = r#"{
      "data": [
        { "id": "20115556", "type": "albums", "meta": { "addedAt": "2026-03-01T10:00:00.000Z" } },
        { "id": "191871116", "type": "albums", "meta": { "addedAt": "2026-02-20T08:30:00.000Z" } }
      ],
      "links": { "meta": { "nextCursor": "albums-2" } },
      "included": [
        { "id": "20115556", "type": "albums",
          "attributes": {
            "title": "Random Access Memories", "numberOfTracks": 13,
            "releaseDate": "2013-05-20", "albumType": "ALBUM",
            "mediaTags": ["HIRES_LOSSLESS", "LOSSLESS"]
          },
          "relationships": {
            "artists": { "data": [ { "id": "8847", "type": "artists" } ] },
            "coverArt": { "data": [
              { "id": "art-video", "type": "artworks" },
              { "id": "art-still", "type": "artworks" }
            ] }
          } },
        { "id": "191871116", "type": "albums",
          "attributes": {
            "title": "Random Access Memories (R.A.M)", "numberOfTrackItems": 4,
            "numberOfItems": 5, "releaseDate": "2021-07-22", "albumType": "EP",
            "mediaTags": ["LOSSLESS"]
          },
          "relationships": {
            "artists": { "data": [ { "id": "27300885", "type": "artists" } ] },
            "coverArt": { "data": [ { "id": "art-ram", "type": "artworks" } ] }
          } },
        { "id": "8847", "type": "artists", "attributes": { "name": "Daft Punk" } },
        { "id": "27300885", "type": "artists", "attributes": { "name": "Lambda Musique" } },
        { "id": "art-video", "type": "artworks", "attributes": {
          "mediaType": "VIDEO",
          "files": [{ "href": "https://resources.tidal.com/videos/ram/320x320.mp4",
                      "meta": { "width": 320, "height": 320 } }] } },
        { "id": "art-still", "type": "artworks", "attributes": {
          "mediaType": "IMAGE",
          "files": [{ "href": "https://resources.tidal.com/images/ram/320x320.jpg",
                      "meta": { "width": 320, "height": 320 } }] } },
        { "id": "art-ram", "type": "artworks", "attributes": {
          "mediaType": "IMAGE",
          "files": [{ "href": "https://resources.tidal.com/images/ram-remix/320x320.jpg",
                      "meta": { "width": 320, "height": 320 } }] } }
      ]
    }"#;

    const FAVORITE_ALBUMS_PAGE_2: &str = r#"{
      "data": [
        { "id": "60258234", "type": "albums", "meta": { "addedAt": "2026-01-05T09:00:00.000Z" } }
      ],
      "included": [
        { "id": "60258234", "type": "albums",
          "attributes": {
            "title": "Discovery", "numberOfItems": 14,
            "releaseDate": "2001-03-12", "albumType": "ALBUM",
            "mediaTags": ["LOSSLESS"]
          },
          "relationships": {
            "artists": { "data": [ { "id": "8847", "type": "artists" } ] },
            "coverArt": { "data": [ { "id": "art-disc", "type": "artworks" } ] }
          } },
        { "id": "8847", "type": "artists", "attributes": { "name": "Daft Punk" } },
        { "id": "art-disc", "type": "artworks", "attributes": {
          "mediaType": "IMAGE",
          "files": [{ "href": "https://resources.tidal.com/images/discovery/320x320.jpg",
                      "meta": { "width": 320, "height": 320 } }] } }
      ]
    }"#;

    const ALBUM_DETAILS: &str = r#"{
      "data": {
        "id": "55", "type": "albums",
        "attributes": {
          "title": "Discovery", "numberOfTracks": 14,
          "releaseDate": "2001-03-12", "albumType": "ALBUM",
          "mediaTags": ["HIRES_LOSSLESS", "LOSSLESS"]
        },
        "relationships": {
          "coverArt": { "data": [
            { "id": "cover-video", "type": "artworks" },
            { "id": "cover-still", "type": "artworks" }
          ] },
          "artists": { "data": [ { "id": "8847", "type": "artists" } ] }
        }
      },
      "included": [
        { "id": "cover-video", "type": "artworks", "attributes": {
          "mediaType": "VIDEO",
          "files": [{ "href": "https://resources.tidal.com/videos/discovery/320x320.mp4",
                      "meta": { "width": 320, "height": 320 } }] } },
        { "id": "cover-still", "type": "artworks", "attributes": {
          "mediaType": "IMAGE",
          "files": [
            { "href": "https://resources.tidal.com/images/discovery/160x160.jpg",
              "meta": { "width": 160, "height": 160 } },
            { "href": "https://resources.tidal.com/images/discovery/320x320.jpg",
              "meta": { "width": 320, "height": 320 } },
            { "href": "https://resources.tidal.com/images/discovery/1080x1080.jpg",
              "meta": { "width": 1080, "height": 1080 } }
          ] } },
        { "id": "8847", "type": "artists", "attributes": { "name": "Daft Punk" } }
      ]
    }"#;

    const ALBUM_TRACKS: &str = r#"{
      "data": [
        { "id": "431291038", "type": "videos", "meta": { "trackNumber": 9, "volumeNumber": 9 } },
        { "id": "431291038", "type": "tracks", "meta": { "trackNumber": 1, "volumeNumber": 1 } },
        { "id": "431291039", "type": "tracks", "meta": { "trackNumber": 2, "volumeNumber": 2 } },
        { "id": "431291040", "type": "tracks" }
      ],
      "included": [
        { "id": "431291038", "type": "tracks",
          "attributes": {
            "title": "One More Time", "duration": "PT5M20S",
            "mediaTags": ["HIRES_LOSSLESS", "LOSSLESS"],
            "album": { "title": "Discovery" }
          },
          "relationships": { "artists": { "data": [
            { "id": "8847", "type": "artists" }
          ] } } },
        { "id": "431291039", "type": "tracks",
          "attributes": {
            "title": "Aerodynamic", "duration": "PT3M27S",
            "trackNumber": 9, "volumeNumber": 9,
            "mediaTags": ["LOSSLESS"]
          },
          "relationships": { "artists": { "data": [
            { "id": "8847", "type": "artists" },
            { "id": "555", "type": "artists" }
          ] } } },
        { "id": "431291040", "type": "tracks",
          "attributes": {
            "title": "Digital Love", "duration": "PT5M1S",
            "trackNumber": 3, "discNumber": 1,
            "mediaTags": ["LOSSLESS"]
          },
          "relationships": { "artists": { "data": [
            { "id": "8847", "type": "artists" }
          ] } } },
        { "id": "8847", "type": "artists", "attributes": { "name": "Daft Punk" } },
        { "id": "555", "type": "artists", "attributes": { "name": "Romanthony" } },
        { "id": "55", "type": "albums", "attributes": { "title": "Discovery" } }
      ]
    }"#;

    #[tokio::test]
    async fn favorite_albums_parses() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/v2/userCollectionAlbums/me/relationships/items"))
            .and(query_param("countryCode", "US"))
            .and(query_param("locale", "en-US"))
            .and(query_param("sort", "-addedAt"))
            .and(query_param("include", "items.artists,items.coverArt"))
            .and(query_param_is_missing("page[cursor]"))
            .respond_with(ResponseTemplate::new(200).set_body_json(fixture(FAVORITE_ALBUMS_PAGE_1)))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/v2/userCollectionAlbums/me/relationships/items"))
            .and(query_param("countryCode", "US"))
            .and(query_param("locale", "en-US"))
            .and(query_param("sort", "-addedAt"))
            .and(query_param("include", "items.artists,items.coverArt"))
            .and(query_param("page[cursor]", "albums-2"))
            .respond_with(ResponseTemplate::new(200).set_body_json(fixture(FAVORITE_ALBUMS_PAGE_2)))
            .expect(1)
            .mount(&server)
            .await;

        let (client, _rx) = test_client(&server);
        let albums = client
            .get_favorite_albums()
            .await
            .expect("favorite albums should parse");

        assert_eq!(
            albums.iter().map(|album| album.id).collect::<Vec<_>>(),
            [20115556, 191871116, 60258234]
        );

        let first = &albums[0];
        assert_eq!(first.title, "Random Access Memories");
        assert_eq!(first.number_of_tracks, Some(13));
        assert_eq!(first.release_date.as_deref(), Some("2013-05-20"));
        assert_eq!(first.album_type.as_deref(), Some("ALBUM"));
        assert_eq!(first.artist_name(), "Daft Punk");
        assert_eq!(
            first.artist.as_ref().and_then(|artist| artist.id),
            Some(8847),
            "album artist keeps the Tidal artist id from the relationship"
        );
        assert_eq!(
            first.artist.as_ref().map(|a| a.artist_id()),
            Some(Some(8847))
        );
        assert_eq!(first.quality_badge(), Some("MAX"));
        assert_eq!(first.added_at.as_deref(), Some("2026-03-01T10:00:00.000Z"));
        assert_eq!(
            first.cover.as_deref(),
            Some("https://resources.tidal.com/images/ram/320x320.jpg"),
            "still artwork wins over the animated one"
        );

        let second = &albums[1];
        assert_eq!(second.title, "Random Access Memories (R.A.M)");
        assert_eq!(
            second.number_of_tracks,
            Some(4),
            "numberOfTrackItems wins over numberOfItems"
        );
        assert_eq!(second.album_type.as_deref(), Some("EP"));
        assert_eq!(second.artist_name(), "Lambda Musique");
        assert_eq!(
            second.artist.as_ref().and_then(|artist| artist.id),
            Some(27300885)
        );
        assert_eq!(second.quality_badge(), Some("HI-FI"));
        assert_eq!(second.added_at.as_deref(), Some("2026-02-20T08:30:00.000Z"));
        assert_eq!(
            second.cover.as_deref(),
            Some("https://resources.tidal.com/images/ram-remix/320x320.jpg")
        );

        let third = &albums[2];
        assert_eq!(third.title, "Discovery");
        assert_eq!(
            third.number_of_tracks,
            Some(14),
            "numberOfItems fallback when no track count is present"
        );
        assert_eq!(third.added_at.as_deref(), Some("2026-01-05T09:00:00.000Z"));
        assert_eq!(third.quality_badge(), Some("HI-FI"));
        assert_eq!(
            third.cover.as_deref(),
            Some("https://resources.tidal.com/images/discovery/320x320.jpg")
        );

        let requests =
            requests_to(&server, "/v2/userCollectionAlbums/me/relationships/items").await;
        assert_eq!(requests.len(), 2);
        assert_eq!(query_values(&requests[1], "page[cursor]"), ["albums-2"]);
    }

    #[tokio::test]
    async fn album_details_and_tracks_parse_with_numbers() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/v2/albums/55"))
            .and(query_param("countryCode", "US"))
            .and(query_param("include", "coverArt,artists"))
            .respond_with(ResponseTemplate::new(200).set_body_json(fixture(ALBUM_DETAILS)))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/v2/albums/55/relationships/items"))
            .and(query_param("countryCode", "US"))
            .and(query_param("locale", "en-US"))
            .and(query_param(
                "include",
                "items.albums.coverArt,items.artists",
            ))
            .and(query_param_is_missing("page[cursor]"))
            .respond_with(ResponseTemplate::new(200).set_body_json(fixture(ALBUM_TRACKS)))
            .expect(1)
            .mount(&server)
            .await;

        let (client, _rx) = test_client(&server);
        let (album, cover_url) = client
            .get_album(55)
            .await
            .expect("album details should parse");
        let still = "https://resources.tidal.com/images/discovery/320x320.jpg";
        assert_eq!(cover_url.as_deref(), Some(still));
        assert_eq!(album.id, 55);
        assert_eq!(album.title, "Discovery");
        assert_eq!(album.number_of_tracks, Some(14));
        assert_eq!(album.release_date.as_deref(), Some("2001-03-12"));
        assert_eq!(album.album_type.as_deref(), Some("ALBUM"));
        assert_eq!(album.artist_name(), "Daft Punk");
        assert_eq!(
            album.artist.as_ref().and_then(|artist| artist.id),
            Some(8847),
            "album detail keeps the Tidal artist id"
        );
        assert_eq!(album.quality_badge(), Some("MAX"));
        assert_eq!(album.cover.as_deref(), Some(still));

        let tracks = client
            .get_album_tracks(55)
            .await
            .expect("album tracks should parse");
        assert_eq!(tracks.len(), 3, "video item references are skipped");
        assert_eq!(tracks[0].id, 431291038);
        assert_eq!(tracks[0].title, "One More Time");
        assert_eq!(tracks[0].duration, 320);
        assert_eq!(tracks[0].artist_names(), "Daft Punk");
        assert_eq!(
            tracks[0]
                .artists
                .iter()
                .map(|artist| artist.id)
                .collect::<Vec<_>>(),
            vec![Some(8847)],
            "track artists keep ids parsed from the relationship references"
        );
        assert_eq!(
            tracks[0].artist.as_ref().and_then(|artist| artist.id),
            Some(8847)
        );
        assert_eq!(
            tracks[0]
                .album
                .as_ref()
                .and_then(|album| album.artist.as_ref())
                .and_then(|artist| artist.id),
            Some(8847),
            "the synthesized album artist copies the identified artist ref"
        );
        assert_eq!(
            tracks[0].track_number,
            Some(1),
            "trackNumber comes from the album item meta"
        );
        assert_eq!(
            tracks[0].disc_number,
            Some(1),
            "volumeNumber comes from the album item meta"
        );
        assert_eq!(tracks[0].album_id(), Some(55));
        assert_eq!(tracks[0].album_title(), "Discovery");
        assert_eq!(tracks[0].quality_badge(), Some("MAX"));
        assert_eq!(tracks[0].playlist_item_id, None);

        assert_eq!(tracks[1].id, 431291039);
        assert_eq!(tracks[1].title, "Aerodynamic");
        assert_eq!(tracks[1].duration, 207);
        assert_eq!(tracks[1].artist_names(), "Daft Punk, Romanthony");
        assert_eq!(
            tracks[1]
                .artists
                .iter()
                .map(|artist| (artist.id, artist.name.as_str()))
                .collect::<Vec<_>>(),
            vec![(Some(8847), "Daft Punk"), (Some(555), "Romanthony")],
            "multiple artists keep their own ids in relationship order"
        );
        assert_eq!(
            tracks[1].track_number,
            Some(2),
            "relationship meta wins over track attributes"
        );
        assert_eq!(
            tracks[1].disc_number,
            Some(2),
            "relationship volumeNumber wins over track attributes"
        );
        assert_eq!(tracks[1].album_id(), Some(55));
        assert_eq!(tracks[1].album_title(), "Discovery");
        assert_eq!(tracks[1].quality_badge(), Some("HI-FI"));

        assert_eq!(tracks[2].id, 431291040);
        assert_eq!(tracks[2].title, "Digital Love");
        assert_eq!(tracks[2].duration, 301);
        assert_eq!(
            tracks[2].track_number,
            Some(3),
            "track attributes remain the fallback when meta has no numbers"
        );
        assert_eq!(tracks[2].disc_number, Some(1));
        assert_eq!(tracks[2].album_id(), Some(55));
        assert_eq!(tracks[2].quality_badge(), Some("HI-FI"));

        let detail_requests = requests_to(&server, "/v2/albums/55").await;
        assert_eq!(detail_requests.len(), 1);
        assert_eq!(
            query_pairs(&detail_requests[0]),
            vec![
                ("countryCode".to_owned(), "US".to_owned()),
                ("include".to_owned(), "coverArt,artists".to_owned()),
            ]
        );
        let track_requests = requests_to(&server, "/v2/albums/55/relationships/items").await;
        assert_eq!(track_requests.len(), 1);
        assert_eq!(
            query_pairs(&track_requests[0]),
            vec![
                ("countryCode".to_owned(), "US".to_owned()),
                ("locale".to_owned(), "en-US".to_owned()),
                (
                    "include".to_owned(),
                    "items.albums.coverArt,items.artists".to_owned()
                ),
            ]
        );
    }

    #[tokio::test]
    async fn album_tracks_follow_next_link_pages() {
        let server = MockServer::start().await;
        const PAGE_1: &str = r#"{
          "data": [ { "id": "1", "type": "tracks" } ],
          "links": { "next": "/albums/55/relationships/items?page%5Bcursor%5D=t2&include=items.albums.coverArt,items.artists&countryCode=US" },
          "included": [
            { "id": "1", "type": "tracks", "attributes": { "title": "First", "duration": "PT1M" } }
          ]
        }"#;
        const PAGE_2: &str = r#"{
          "data": [ { "id": "2", "type": "tracks" } ],
          "included": [
            { "id": "2", "type": "tracks", "attributes": { "title": "Second", "duration": "PT2M" } }
          ]
        }"#;
        Mock::given(method("GET"))
            .and(path("/v2/albums/55/relationships/items"))
            .and(query_param_is_missing("page[cursor]"))
            .respond_with(ResponseTemplate::new(200).set_body_json(fixture(PAGE_1)))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/v2/albums/55/relationships/items"))
            .and(query_param("page[cursor]", "t2"))
            .and(query_param(
                "include",
                "items.albums.coverArt,items.artists",
            ))
            .and(query_param("countryCode", "US"))
            .respond_with(ResponseTemplate::new(200).set_body_json(fixture(PAGE_2)))
            .expect(1)
            .mount(&server)
            .await;

        let (client, _rx) = test_client(&server);
        let tracks = client
            .get_album_tracks(55)
            .await
            .expect("album tracks should follow links.next");
        assert_eq!(
            tracks
                .iter()
                .map(|track| track.title.as_str())
                .collect::<Vec<_>>(),
            ["First", "Second"]
        );
        assert_eq!(
            query_values(
                &requests_to(&server, "/v2/albums/55/relationships/items").await[1],
                "include"
            ),
            ["items.albums.coverArt,items.artists"],
            "include is not duplicated when the next link already carries it"
        );
    }

    #[test]
    fn favorite_albums_membership_survives_missing_included_object() {
        let resp = serde_json::json!({
            "data": [
                { "id": "20115556", "type": "albums" },
                { "id": "191871116", "type": "albums" }
            ],
            "included": [
                { "id": "20115556", "type": "albums", "attributes": { "title": "Present" } }
            ]
        });
        let (parsed, next) = super::parse_favorite_albums_page(&resp);
        assert!(next.is_none());
        assert_eq!(parsed.albums.len(), 1);
        assert_eq!(parsed.albums[0].id, 20115556);
        assert_eq!(
            parsed.member_ids,
            std::collections::HashSet::from([20115556, 191871116]),
            "missing included album still proves membership"
        );

        let null_included = serde_json::json!({
            "data": { "relationships": { "items": { "data": [
                { "id": "7", "type": "albums" }
            ] } } },
            "included": null
        });
        let (parsed, _) = super::parse_favorite_albums_page(&null_included);
        assert!(parsed.albums.is_empty());
        assert_eq!(parsed.member_ids, std::collections::HashSet::from([7]));

        let (parsed, _) = super::parse_favorite_albums_page(&serde_json::json!({}));
        assert!(parsed.albums.is_empty());
        assert!(parsed.member_ids.is_empty());
    }

    #[test]
    fn album_track_rows_resolve_album_cover_from_nested_include() {
        let resp = serde_json::json!({
            "data": [{"id": "1", "type": "tracks", "meta": {"trackNumber": 1}}],
            "included": [
                {"id": "1", "type": "tracks", "attributes": {"title": "First", "duration": "PT1M"},
                 "relationships": {"artists": {"data": [{"id": "7", "type": "artists"}]}}},
                {"id": "7", "type": "artists", "attributes": {"name": "Band"}},
                {"id": "55", "type": "albums", "attributes": {"title": "Album"},
                 "relationships": {"coverArt": {"data": [{"id": "art", "type": "artworks"}]}}},
                {"id": "art", "type": "artworks", "attributes": {"mediaType": "IMAGE", "files": [
                    {"href": "https://resources.tidal.com/images/album-55/320x320.jpg", "meta": {"width": 320, "height": 320}}
                ]}}
            ]
        });
        let (tracks, _) = super::parse_album_tracks_page(&resp, 55);
        assert_eq!(tracks[0].album_id(), Some(55));
        assert_eq!(tracks[0].album_title(), "Album");
        assert_eq!(
            tracks[0].cover(),
            Some("https://resources.tidal.com/images/album-55/320x320.jpg")
        );
    }
}
