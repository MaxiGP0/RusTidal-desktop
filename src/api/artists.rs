//! Artist catalogue (profile, top tracks, albums, biography) and the
//! followed-artists collection.

use serde_json::Value;

use super::*;

/// Parses one page of `/userCollectionArtists/me`, handling both the
/// collection envelope and the flat relationship shape. Relationship item ids
/// are recorded as membership even when the included artist object is missing
/// or unparseable.
fn parse_favorite_artists_page(resp: &Value) -> (FavoriteArtists, Option<NextPage>) {
    let refs: Vec<&Value> = resp
        .get("data")
        .and_then(|data| {
            data.pointer("/relationships/items/data")
                .and_then(Value::as_array)
                .or_else(|| data.as_array())
        })
        .map(|refs| refs.iter().collect())
        .unwrap_or_default();
    let artist_map = build_included_map(resp, "artists");
    let artwork_map = build_included_map(resp, "artworks");
    let mut artists = Vec::new();
    let mut member_ids = HashSet::new();
    for item_ref in refs {
        let Some(id) = item_ref.get("id").and_then(Value::as_str) else {
            continue;
        };
        let member_id = id.parse::<u64>().ok();
        if let Some(member_id) = member_id {
            member_ids.insert(member_id);
        }
        let Some(artist_obj) = artist_map.get(id) else {
            continue;
        };
        artists.push(Artist {
            id: member_id.unwrap_or(0),
            name: artist_obj
                .pointer("/attributes/name")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned(),
            added_at: item_ref
                .pointer("/meta/addedAt")
                .and_then(Value::as_str)
                .map(str::to_owned),
            picture: resolve_profile_art(artist_obj, &artwork_map),
        });
    }
    (
        FavoriteArtists {
            artists,
            member_ids,
        },
        parse_next_page(resp, Some("items")),
    )
}

/// Parses `GET /artists/{id}?locale=en-US&include=profileArt`.
fn parse_artist_profile(resp: &Value, fallback_id: u64) -> ArtistProfile {
    let Some(data) = resp.get("data").filter(|data| data.is_object()) else {
        return ArtistProfile {
            id: fallback_id,
            name: String::new(),
            picture: None,
        };
    };
    let id = data
        .get("id")
        .and_then(Value::as_str)
        .and_then(|raw| raw.parse::<u64>().ok())
        .unwrap_or(fallback_id);
    let artwork_map = build_included_map(resp, "artworks");
    ArtistProfile {
        id,
        name: data
            .pointer("/attributes/name")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned(),
        picture: resolve_profile_art(data, &artwork_map),
    }
}

/// Parses one page of `/artists/{id}/relationships/albums`.
fn parse_artist_albums_page(resp: &Value) -> (Vec<Album>, Option<NextPage>) {
    let album_map = build_included_map(resp, "albums");
    let artist_map = build_artist_map(resp);
    let artwork_map = build_included_map(resp, "artworks");
    let mut albums = Vec::new();
    if let Some(refs) = resp.get("data").and_then(Value::as_array) {
        for item_ref in refs {
            let Some(id) = item_ref.get("id").and_then(Value::as_str) else {
                continue;
            };
            let Some(album_obj) = album_map.get(id) else {
                continue;
            };
            if let Some(album) = build_album(Some(id), album_obj, &artist_map, &artwork_map) {
                albums.push(album);
            }
        }
    }
    (albums, parse_next_page(resp, None))
}

/// Removes TIDAL/Wimp inline markup from a biography while keeping the visible
/// text: `[wimpLink artistId="123"]Name[/wimpLink]` becomes `Name`; other wimp
/// tags are dropped; common HTML entities are decoded and whitespace collapsed.
fn clean_artist_bio(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut rest = raw;
    while let Some(start) = rest.find('[') {
        out.push_str(&rest[..start]);
        let after = &rest[start..];
        let Some(end) = after.find(']') else {
            out.push('[');
            rest = &after[1..];
            continue;
        };
        let tag = after[1..end].trim().to_ascii_lowercase();
        if tag.starts_with("wimplink") || tag.starts_with("/wimplink") || tag.starts_with("/wimp") {
            rest = &after[end + 1..];
            continue;
        }
        out.push('[');
        rest = &after[1..];
    }
    out.push_str(rest);
    let decoded = out
        .replace("&nbsp;", " ")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&apos;", "'")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&amp;", "&");
    decoded.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Extracts `attributes.text` from the biography object in `included` and
/// strips TIDAL's inline `[wimpLink ...]...[/wimpLink]` markup.
fn parse_artist_bio(resp: &Value) -> String {
    let Some(included) = resp.get("included").and_then(Value::as_array) else {
        return String::new();
    };
    let text_of = |item: &Value| {
        item.pointer("/attributes/text")
            .and_then(Value::as_str)
            .map(clean_artist_bio)
    };
    for item in included {
        if matches!(
            item.get("type").and_then(Value::as_str),
            Some("biographies") | Some("biography")
        ) && let Some(text) = text_of(item)
        {
            return text;
        }
    }
    included.first().and_then(text_of).unwrap_or_default()
}

const FOLLOW_ARTIST_GUIDANCE: (&str, &str) = (
    "set_follow_artist",
    "refresh following/artists before retrying",
);

impl ApiClient {
    #[cfg(test)]
    pub async fn get_favorite_artists(&self) -> Result<Vec<Artist>, ApiError> {
        Ok(self.get_favorite_artists_collection().await?.artists)
    }

    /// Fetches followed artists with both renderable rows and authoritative
    /// relationship membership ids across all pages.
    pub async fn get_favorite_artists_collection(&self) -> Result<FavoriteArtists, ApiError> {
        let params = [
            ("locale", "en-US".to_owned()),
            ("include", "items.profileArt".to_owned()),
        ];
        self.fetch_openapi_pages(
            "/userCollectionArtists/me",
            &params,
            Some("items.profileArt"),
            FavoriteArtists::default(),
            |resp, acc| {
                let (mut page, next) = parse_favorite_artists_page(resp);
                acc.artists.append(&mut page.artists);
                acc.member_ids.extend(page.member_ids);
                next
            },
        )
        .await
    }

    pub async fn get_artist_profile(&self, artist_id: u64) -> Result<ArtistProfile, ApiError> {
        let resp: Value = self
            .get_openapi(
                &format!("/artists/{artist_id}"),
                &[
                    ("locale", "en-US".to_owned()),
                    ("include", "profileArt".to_owned()),
                ],
            )
            .await?;
        Ok(parse_artist_profile(&resp, artist_id))
    }

    pub async fn get_artist_top_tracks(&self, artist_id: u64) -> Result<Vec<Track>, ApiError> {
        let params = [
            ("locale", "en-US".to_owned()),
            (
                "include",
                "tracks.albums.coverArt,tracks.artists".to_owned(),
            ),
            ("collapseBy", "FINGERPRINT".to_owned()),
        ];
        self.fetch_openapi_all(
            &format!("/artists/{artist_id}/relationships/tracks"),
            &params,
            Some("tracks.albums.coverArt,tracks.artists"),
            |resp| {
                (
                    super::playlists::parse_track_relationship_items(resp),
                    parse_next_page(resp, None),
                )
            },
        )
        .await
    }

    pub async fn get_artist_albums(
        &self,
        artist_id: u64,
        kind: AlbumKind,
    ) -> Result<Vec<Album>, ApiError> {
        let params = [
            ("locale", "en-US".to_owned()),
            ("include", "albums.coverArt,albums.artists".to_owned()),
        ];
        let albums = self
            .fetch_openapi_all(
                &format!("/artists/{artist_id}/relationships/albums"),
                &params,
                Some("albums.coverArt,albums.artists"),
                parse_artist_albums_page,
            )
            .await?;
        let wanted = match kind {
            AlbumKind::Albums => "ALBUM",
            AlbumKind::Eps => "EP",
            AlbumKind::Singles => "SINGLE",
        };
        Ok(albums
            .into_iter()
            .filter(|album| album.album_type.as_deref() == Some(wanted))
            .collect())
    }

    pub async fn get_artist_bio(&self, artist_id: u64) -> Result<String, ApiError> {
        let resp: Value = self
            .get_openapi(
                &format!("/artists/{artist_id}/relationships/biography"),
                &[("include", "biography".to_owned())],
            )
            .await?;
        Ok(parse_artist_bio(&resp))
    }

    /// Follows or unfollows an artist.
    ///
    /// Outcome-unknown errors (lost/truncated response, a 3xx redirect that
    /// is not followed, or a 5xx/429 answer) mean the follow change may
    /// already have been applied: callers must reconcile/reload the followed
    /// artists collection before offering a retry instead of rolling back
    /// optimistic state (Task 12 UI does this). A definite pre-send connect
    /// failure stays plain [`ApiError::Transport`]; direct 4xx rejections
    /// stay ordinary [`ApiError::Api`] errors.
    pub async fn set_follow_artist(&self, artist_id: u64, follow: bool) -> Result<(), ApiError> {
        let body = serde_json::json!({"data": [{"id": artist_id.to_string(), "type": "artists"}]});
        let path = "/userCollectionArtists/me/relationships/items";
        let method = if follow { Method::POST } else { Method::DELETE };
        self.send_mutation_raw(method, path, Some(&body), FOLLOW_ARTIST_GUIDANCE)
            .await?;
        if follow {
            tracing::debug!(artist_id, "followed artist");
        } else {
            tracing::debug!(artist_id, "unfollowed artist");
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::test_support::*;
    use wiremock::matchers::{method, path, query_param, query_param_is_missing};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    const FAVORITE_ARTISTS_PAGE_1: &str = r#"{
      "data": {
        "id": "me", "type": "userCollectionArtists",
        "attributes": { "numberOfItems": 2 },
        "relationships": { "items": { "data": [
          { "id": "8847", "type": "artists", "meta": { "addedAt": "2026-04-01T12:00:00.000Z" } }
        ] } }
      },
      "links": { "meta": { "nextCursor": "artists-2" } },
      "included": [
        { "id": "8847", "type": "artists", "attributes": { "name": "Daft Punk" },
          "relationships": { "profileArt": { "data": [
            { "id": "art-dp", "type": "artworks" }
          ] } } },
        { "id": "art-dp", "type": "artworks", "attributes": {
          "mediaType": "IMAGE",
          "files": [{ "href": "https://resources.tidal.com/images/dp/320x320.jpg",
                      "meta": { "width": 320, "height": 320 } }] } }
      ]
    }"#;

    const FAVORITE_ARTISTS_PAGE_2: &str = r#"{
      "data": {
        "id": "me", "type": "userCollectionArtists",
        "attributes": { "numberOfItems": 2 },
        "relationships": { "items": { "data": [
          { "id": "19368", "type": "artists", "meta": { "addedAt": "2026-03-15T09:00:00.000Z" } }
        ] } }
      },
      "included": [
        { "id": "19368", "type": "artists", "attributes": { "name": "Avenged Sevenfold" } }
      ]
    }"#;

    const ARTIST_PROFILE: &str = r#"{
      "data": {
        "id": "77", "type": "artists",
        "attributes": { "name": "Daft Punk" },
        "relationships": { "profileArt": { "data": [
          { "id": "art-profile-video", "type": "artworks" },
          { "id": "art-profile", "type": "artworks" }
        ] } }
      },
      "included": [
        { "id": "art-profile-video", "type": "artworks", "attributes": {
          "mediaType": "VIDEO",
          "files": [{ "href": "https://resources.tidal.com/videos/profile/320x320.mp4",
                      "meta": { "width": 320, "height": 320 } }] } },
        { "id": "art-profile", "type": "artworks", "attributes": {
          "mediaType": "IMAGE",
          "files": [
            { "href": "https://resources.tidal.com/images/profile/160x160.jpg",
              "meta": { "width": 160, "height": 160 } },
            { "href": "https://resources.tidal.com/images/profile/480x480.jpg",
              "meta": { "width": 480, "height": 480 } },
            { "href": "https://resources.tidal.com/images/profile/1080x1080.jpg",
              "meta": { "width": 1080, "height": 1080 } }
          ] } }
      ]
    }"#;

    const ARTIST_ALBUMS: &str = r#"{
      "data": [
        { "id": "1001", "type": "albums" },
        { "id": "1002", "type": "albums" },
        { "id": "1003", "type": "albums" }
      ],
      "included": [
        { "id": "1001", "type": "albums",
          "attributes": {
            "title": "Discovery", "albumType": "ALBUM", "numberOfItems": 14,
            "releaseDate": "2001-03-12", "mediaTags": ["HIRES_LOSSLESS", "LOSSLESS"]
          },
          "relationships": {
            "artists": { "data": [ { "id": "8847", "type": "artists" } ] },
            "coverArt": { "data": [ { "id": "art-1001", "type": "artworks" } ] }
          } },
        { "id": "1002", "type": "albums",
          "attributes": {
            "title": "Random Access Memories (R.A.M)", "albumType": "EP", "numberOfItems": 4,
            "releaseDate": "2021-07-22", "mediaTags": ["LOSSLESS"]
          },
          "relationships": {
            "artists": { "data": [ { "id": "8847", "type": "artists" } ] },
            "coverArt": { "data": [ { "id": "art-ep-missing", "type": "artworks" } ] }
          } },
        { "id": "1003", "type": "albums",
          "attributes": {
            "title": "Get Lucky", "albumType": "SINGLE", "numberOfItems": 1,
            "releaseDate": "2013-04-19"
          },
          "relationships": {
            "artists": { "data": [ { "id": "8847", "type": "artists" } ] }
          } },
        { "id": "8847", "type": "artists", "attributes": { "name": "Daft Punk" } },
        { "id": "art-1001", "type": "artworks", "attributes": {
          "mediaType": "IMAGE",
          "files": [{ "href": "https://resources.tidal.com/images/discovery/320x320.jpg",
                      "meta": { "width": 320, "height": 320 } }] } }
      ]
    }"#;

    const ARTIST_TOP_TRACKS: &str = r#"{
      "data": [
        { "id": "431291038", "type": "tracks" }
      ],
      "included": [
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
        { "id": "8847", "type": "artists", "attributes": { "name": "Daft Punk" } }
      ]
    }"#;

    #[tokio::test]
    async fn favorite_artists_parse() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/v2/userCollectionArtists/me"))
            .and(query_param("countryCode", "US"))
            .and(query_param("locale", "en-US"))
            .and(query_param("include", "items.profileArt"))
            .and(query_param_is_missing("page[cursor]"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(fixture(FAVORITE_ARTISTS_PAGE_1)),
            )
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/v2/userCollectionArtists/me"))
            .and(query_param("countryCode", "US"))
            .and(query_param("locale", "en-US"))
            .and(query_param("include", "items.profileArt"))
            .and(query_param("page[cursor]", "artists-2"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(fixture(FAVORITE_ARTISTS_PAGE_2)),
            )
            .expect(1)
            .mount(&server)
            .await;

        let (client, _rx) = test_client(&server);
        let artists = client
            .get_favorite_artists()
            .await
            .expect("favorite artists should parse");

        assert_eq!(artists.len(), 2);
        assert_eq!(artists[0].id, 8847);
        assert_eq!(artists[0].name, "Daft Punk");
        assert_eq!(
            artists[0].added_at.as_deref(),
            Some("2026-04-01T12:00:00.000Z")
        );
        assert_eq!(
            artists[0].picture.as_deref(),
            Some("https://resources.tidal.com/images/dp/320x320.jpg")
        );
        assert_eq!(artists[1].id, 19368);
        assert_eq!(artists[1].name, "Avenged Sevenfold");
        assert_eq!(
            artists[1].added_at.as_deref(),
            Some("2026-03-15T09:00:00.000Z")
        );
        assert_eq!(artists[1].picture, None);

        let requests = requests_to(&server, "/v2/userCollectionArtists/me").await;
        assert_eq!(requests.len(), 2);
        assert_eq!(
            query_pairs(&requests[0]),
            vec![
                ("countryCode".to_owned(), "US".to_owned()),
                ("locale".to_owned(), "en-US".to_owned()),
                ("include".to_owned(), "items.profileArt".to_owned()),
            ]
        );
        assert_eq!(query_values(&requests[1], "page[cursor]"), ["artists-2"]);
        assert_eq!(query_values(&requests[1], "include"), ["items.profileArt"]);
    }

    #[tokio::test]
    async fn favorite_artists_without_artwork_object_keep_picture_none() {
        let server = MockServer::start().await;
        const NO_ARTWORK: &str = r#"{
          "data": {
            "id": "me", "type": "userCollectionArtists",
            "relationships": { "items": { "data": [
              { "id": "8847", "type": "artists", "meta": { "addedAt": "2026-04-01T12:00:00.000Z" } }
            ] } }
          },
          "included": [
            { "id": "8847", "type": "artists", "attributes": { "name": "Daft Punk" },
              "relationships": { "profileArt": { "data": [
                { "id": "art-not-included", "type": "artworks" }
              ] } } }
          ]
        }"#;
        Mock::given(method("GET"))
            .and(path("/v2/userCollectionArtists/me"))
            .and(query_param("include", "items.profileArt"))
            .respond_with(ResponseTemplate::new(200).set_body_json(fixture(NO_ARTWORK)))
            .expect(1)
            .mount(&server)
            .await;

        let (client, _rx) = test_client(&server);
        let artists = client
            .get_favorite_artists()
            .await
            .expect("favorite artists should parse without artwork object");
        assert_eq!(artists.len(), 1);
        assert_eq!(artists[0].name, "Daft Punk");
        assert_eq!(
            artists[0].picture, None,
            "a profileArt reference without its artwork object must not leak a raw artwork id"
        );
    }

    #[tokio::test]
    async fn artist_profile_parses_picture() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/v2/artists/77"))
            .and(query_param("countryCode", "US"))
            .and(query_param("locale", "en-US"))
            .and(query_param("include", "profileArt"))
            .respond_with(ResponseTemplate::new(200).set_body_json(fixture(ARTIST_PROFILE)))
            .expect(1)
            .mount(&server)
            .await;

        let (client, _rx) = test_client(&server);
        let profile = client
            .get_artist_profile(77)
            .await
            .expect("artist profile should parse");

        assert_eq!(profile.id, 77);
        assert_eq!(profile.name, "Daft Punk");
        assert_eq!(
            profile.picture.as_deref(),
            Some("https://resources.tidal.com/images/profile/480x480.jpg"),
            "still artwork is preferred and capped at the largest size <= 480"
        );

        let requests = requests_to(&server, "/v2/artists/77").await;
        assert_eq!(requests.len(), 1);
        assert_eq!(
            query_pairs(&requests[0]),
            vec![
                ("countryCode".to_owned(), "US".to_owned()),
                ("locale".to_owned(), "en-US".to_owned()),
                ("include".to_owned(), "profileArt".to_owned()),
            ]
        );
    }

    #[tokio::test]
    async fn artist_albums_filters_kind() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/v2/artists/77/relationships/albums"))
            .and(query_param("countryCode", "US"))
            .and(query_param("locale", "en-US"))
            .and(query_param("include", "albums.coverArt,albums.artists"))
            .respond_with(ResponseTemplate::new(200).set_body_json(fixture(ARTIST_ALBUMS)))
            .expect(3)
            .mount(&server)
            .await;

        let (client, _rx) = test_client(&server);

        let albums = client
            .get_artist_albums(77, AlbumKind::Albums)
            .await
            .expect("albums");
        assert_eq!(albums.len(), 1);
        assert_eq!(albums[0].id, 1001);
        assert_eq!(albums[0].title, "Discovery");
        assert_eq!(albums[0].album_type.as_deref(), Some("ALBUM"));
        assert_eq!(albums[0].number_of_tracks, Some(14));
        assert_eq!(albums[0].release_date.as_deref(), Some("2001-03-12"));
        assert_eq!(albums[0].artist_name(), "Daft Punk");
        assert_eq!(albums[0].quality_badge(), Some("MAX"));
        assert_eq!(
            albums[0].cover.as_deref(),
            Some("https://resources.tidal.com/images/discovery/320x320.jpg")
        );

        let eps = client
            .get_artist_albums(77, AlbumKind::Eps)
            .await
            .expect("eps");
        assert_eq!(eps.len(), 1);
        assert_eq!(eps[0].id, 1002);
        assert_eq!(eps[0].album_type.as_deref(), Some("EP"));
        assert_eq!(eps[0].number_of_tracks, Some(4));
        assert_eq!(eps[0].quality_badge(), Some("HI-FI"));
        assert_eq!(
            eps[0].cover, None,
            "a coverArt reference whose artwork object was not included yields no cover, never the raw artwork id"
        );

        let singles = client
            .get_artist_albums(77, AlbumKind::Singles)
            .await
            .expect("singles");
        assert_eq!(singles.len(), 1);
        assert_eq!(singles[0].id, 1003);
        assert_eq!(singles[0].album_type.as_deref(), Some("SINGLE"));
        assert_eq!(singles[0].number_of_tracks, Some(1));
        assert_eq!(singles[0].release_date.as_deref(), Some("2013-04-19"));
        assert_eq!(singles[0].quality_badge(), None);

        let requests = requests_to(&server, "/v2/artists/77/relationships/albums").await;
        assert_eq!(requests.len(), 3);
        assert_eq!(
            query_pairs(&requests[0]),
            vec![
                ("countryCode".to_owned(), "US".to_owned()),
                ("locale".to_owned(), "en-US".to_owned()),
                (
                    "include".to_owned(),
                    "albums.coverArt,albums.artists".to_owned()
                ),
            ]
        );
    }

    #[tokio::test]
    async fn artist_top_tracks_parse_tracks() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/v2/artists/77/relationships/tracks"))
            .and(query_param("countryCode", "US"))
            .and(query_param("locale", "en-US"))
            .and(query_param(
                "include",
                "tracks.albums.coverArt,tracks.artists",
            ))
            .and(query_param("collapseBy", "FINGERPRINT"))
            .respond_with(ResponseTemplate::new(200).set_body_json(fixture(ARTIST_TOP_TRACKS)))
            .expect(1)
            .mount(&server)
            .await;

        let (client, _rx) = test_client(&server);
        let tracks = client
            .get_artist_top_tracks(77)
            .await
            .expect("top tracks should parse");
        assert_eq!(tracks.len(), 1);
        assert_eq!(tracks[0].id, 431291038);
        assert_eq!(tracks[0].title, "One More Time");
        assert_eq!(tracks[0].duration, 320);
        assert_eq!(tracks[0].artist_names(), "Daft Punk");
        assert_eq!(tracks[0].album_id(), Some(55));
        assert_eq!(tracks[0].album_title(), "Discovery");
        assert_eq!(tracks[0].quality_badge(), Some("MAX"));
        assert_eq!(tracks[0].track_number, Some(1));
        assert_eq!(tracks[0].disc_number, Some(1));
        assert_eq!(tracks[0].playlist_item_id, None);

        let requests = requests_to(&server, "/v2/artists/77/relationships/tracks").await;
        assert_eq!(requests.len(), 1);
        assert_eq!(
            query_pairs(&requests[0]),
            vec![
                ("countryCode".to_owned(), "US".to_owned()),
                ("locale".to_owned(), "en-US".to_owned()),
                (
                    "include".to_owned(),
                    "tracks.albums.coverArt,tracks.artists".to_owned()
                ),
                ("collapseBy".to_owned(), "FINGERPRINT".to_owned()),
            ]
        );
    }

    #[tokio::test]
    async fn artist_bio_extracts_text_and_missing_is_empty() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/v2/artists/77/relationships/biography"))
            .and(query_param("countryCode", "US"))
            .and(query_param("include", "biography"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "data": { "id": "77", "type": "artists" },
                "included": [{
                    "id": "bio-77", "type": "biographies",
                    "attributes": { "text": "Daft Punk are a French electronic music duo." }
                }]
            })))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/v2/artists/78/relationships/biography"))
            .and(query_param("countryCode", "US"))
            .and(query_param("include", "biography"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "data": { "id": "78", "type": "artists" },
                "included": []
            })))
            .expect(1)
            .mount(&server)
            .await;

        let (client, _rx) = test_client(&server);
        let bio = client.get_artist_bio(77).await.expect("bio should parse");
        assert_eq!(bio, "Daft Punk are a French electronic music duo.");

        let missing = client
            .get_artist_bio(78)
            .await
            .expect("missing bio is an empty string");
        assert_eq!(missing, "");

        let requests = requests_to(&server, "/v2/artists/77/relationships/biography").await;
        assert_eq!(requests.len(), 1);
        assert_eq!(
            query_pairs(&requests[0]),
            vec![
                ("countryCode".to_owned(), "US".to_owned()),
                ("include".to_owned(), "biography".to_owned()),
            ]
        );
    }

    #[test]
    fn artist_bio_strips_wimp_links_entities_and_extra_whitespace() {
        let resp = serde_json::json!({
            "included": [{
                "id": "bio", "type": "biographies",
                "attributes": { "text": "[wimpLink artistId=\"29966904\"]Milo J[/wimpLink] is the alias of &quot;Milo&quot;.\n\n  Second   line &amp; more.[/wimpLink]" }
            }]
        });
        assert_eq!(
            parse_artist_bio(&resp),
            "Milo J is the alias of \"Milo\". Second line & more."
        );
    }

    #[test]
    fn favorite_artists_membership_survives_missing_included_object() {
        let resp = serde_json::json!({
            "data": { "relationships": { "items": { "data": [
                { "id": "8847", "type": "artists" },
                { "id": "19368", "type": "artists" }
            ] } } },
            "included": [
                { "id": "8847", "type": "artists", "attributes": { "name": "Daft Punk" } }
            ]
        });
        let (parsed, next) = super::parse_favorite_artists_page(&resp);
        assert!(next.is_none());
        assert_eq!(parsed.artists.len(), 1);
        assert_eq!(parsed.artists[0].id, 8847);
        assert_eq!(
            parsed.member_ids,
            std::collections::HashSet::from([8847, 19368]),
            "missing included artist still proves membership"
        );

        let null_included = serde_json::json!({
            "data": { "relationships": { "items": { "data": [
                { "id": "5", "type": "artists" }
            ] } } },
            "included": null
        });
        let (parsed, _) = super::parse_favorite_artists_page(&null_included);
        assert!(parsed.artists.is_empty());
        assert_eq!(parsed.member_ids, std::collections::HashSet::from([5]));

        let (parsed, _) = super::parse_favorite_artists_page(&serde_json::json!({}));
        assert!(parsed.artists.is_empty());
        assert!(parsed.member_ids.is_empty());
    }
}
