//! Search across tracks, albums, artists and playlists.
//!
//! The v2 search endpoint returns two shapes: the initial request nests results
//! under a `searchResults` object with relationships, while cursor pages return
//! a flat `data` array and a top-level `links.next`.

use serde_json::Value;

use super::*;

/// Result refs, next cursor and total extracted from either search shape:
/// the initial nested `searchResults` object or a flat cursor page.
struct SearchEnvelope<'a> {
    refs: Vec<&'a Value>,
    next: Option<String>,
    total: Option<u32>,
}

/// Path component of the continuation link the caller passed to reach the
/// current page (e.g. `/searchResults/{id}/relationships/albums`). Cursor-only
/// responses reuse it so the search id and result category are preserved.
fn continuation_path(next: Option<&str>) -> Option<String> {
    let next = next?.trim();
    if next.is_empty() {
        return None;
    }
    let without_query = next.split(['?', '#']).next().unwrap_or(next);
    if without_query.starts_with('/') {
        return Some(without_query.to_owned());
    }
    if let Some((_, rest)) = without_query.split_once("://")
        && let Some(index) = rest.find('/')
    {
        return Some(rest[index..].to_owned());
    }
    if without_query.contains('/') {
        return Some(format!("/{without_query}"));
    }
    None
}

fn search_envelope<'a>(
    resp: &'a Value,
    kind: &str,
    fallback_path: Option<&str>,
) -> SearchEnvelope<'a> {
    let Some(data) = resp.get("data").and_then(Value::as_array) else {
        return SearchEnvelope {
            refs: Vec::new(),
            next: None,
            total: None,
        };
    };
    if let Some(first) = data
        .first()
        .filter(|first| first.get("relationships").is_some())
    {
        let rel = first.get("relationships").and_then(|rels| rels.get(kind));
        let refs = rel
            .and_then(|rel| rel.get("data"))
            .and_then(Value::as_array)
            .map(|refs| refs.iter().collect())
            .unwrap_or_default();
        let search_id = first.get("id").and_then(Value::as_str);
        let next = non_empty_string(rel.and_then(|rel| rel.pointer("/links/next"))).or_else(|| {
            let cursor =
                non_empty_string(rel.and_then(|rel| rel.pointer("/links/meta/nextCursor")))?;
            let id = search_id?;
            Some(format!(
                "/searchResults/{id}/relationships/{kind}?page%5Bcursor%5D={}",
                encode_query_value(&cursor)
            ))
        });
        let total = value_u32(first.pointer("/attributes/totalNumberOfResults"));
        SearchEnvelope { refs, next, total }
    } else {
        let refs = data.iter().collect();
        let next = non_empty_string(resp.pointer("/links/next")).or_else(|| {
            let cursor = non_empty_string(resp.pointer("/links/meta/nextCursor"))?;
            let path = fallback_path?;
            let separator = if path.contains('?') { '&' } else { '?' };
            Some(format!(
                "{path}{separator}page%5Bcursor%5D={}",
                encode_query_value(&cursor)
            ))
        });
        SearchEnvelope {
            refs,
            next,
            total: None,
        }
    }
}

fn parse_search_tracks_page(resp: &Value, fallback_path: Option<&str>) -> SearchPage<Track> {
    let env = search_envelope(resp, "tracks", fallback_path);
    let track_map = build_included_map(resp, "tracks");
    let artist_map = build_artist_map(resp);
    let album_map = build_included_map(resp, "albums");
    let artwork_map = build_included_map(resp, "artworks");
    let mut items = Vec::new();
    for item_ref in env.refs {
        let Some(id) = item_ref.get("id").and_then(Value::as_str) else {
            continue;
        };
        let Some(track_obj) = track_map.get(id) else {
            continue;
        };
        if let Some(mut track) = build_track(id, track_obj, &artist_map) {
            fill_track_album_metadata(&mut track, &album_map, &artwork_map);
            items.push(track);
        }
    }
    SearchPage {
        items,
        next: env.next,
        total: env.total,
    }
}

fn parse_search_albums_page(resp: &Value, fallback_path: Option<&str>) -> SearchPage<Album> {
    let env = search_envelope(resp, "albums", fallback_path);
    let album_map = build_included_map(resp, "albums");
    let artist_map = build_artist_map(resp);
    let artwork_map = build_included_map(resp, "artworks");
    let mut items = Vec::new();
    for item_ref in env.refs {
        let Some(id) = item_ref.get("id").and_then(Value::as_str) else {
            continue;
        };
        let Some(album_obj) = album_map.get(id) else {
            continue;
        };
        if let Some(album) = build_album(Some(id), album_obj, &artist_map, &artwork_map) {
            items.push(album);
        }
    }
    SearchPage {
        items,
        next: env.next,
        total: env.total,
    }
}

fn parse_search_artists_page(resp: &Value, fallback_path: Option<&str>) -> SearchPage<Artist> {
    let env = search_envelope(resp, "artists", fallback_path);
    let artist_map = build_included_map(resp, "artists");
    let artwork_map = build_included_map(resp, "artworks");
    let mut items = Vec::new();
    for item_ref in env.refs {
        let Some(id) = item_ref.get("id").and_then(Value::as_str) else {
            continue;
        };
        let Some(artist_obj) = artist_map.get(id) else {
            continue;
        };
        let Ok(id) = id.parse::<u64>() else {
            continue;
        };
        items.push(Artist {
            id,
            name: artist_obj
                .pointer("/attributes/name")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned(),
            added_at: None,
            picture: resolve_profile_art(artist_obj, &artwork_map),
        });
    }
    SearchPage {
        items,
        next: env.next,
        total: env.total,
    }
}

fn parse_search_playlists_page(resp: &Value, fallback_path: Option<&str>) -> SearchPage<Playlist> {
    let env = search_envelope(resp, "playlists", fallback_path);
    let playlist_map = build_included_map(resp, "playlists");
    let artwork_map = build_included_map(resp, "artworks");
    let mut items = Vec::new();
    for item_ref in env.refs {
        let Some(uuid) = item_ref.get("id").and_then(Value::as_str) else {
            continue;
        };
        let Some(playlist_obj) = playlist_map.get(uuid) else {
            continue;
        };
        let empty = serde_json::Map::new();
        let attrs = playlist_obj
            .get("attributes")
            .and_then(Value::as_object)
            .unwrap_or(&empty);
        items.push(Playlist {
            uuid: uuid.to_owned(),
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
            cover: resolve_cover_art(playlist_obj, &artwork_map),
            added_at: None,
            playlist_type: attrs
                .get("playlistType")
                .and_then(Value::as_str)
                .map(str::to_owned),
        });
    }
    SearchPage {
        items,
        next: env.next,
        total: env.total,
    }
}

impl ApiClient {
    async fn search_request(
        &self,
        query: &str,
        next: Option<&str>,
        include: &str,
    ) -> Result<Value, ApiError> {
        match next {
            // Continuation origin is validated inside get_openapi_link before
            // any token selection/refresh or API work.
            Some(next) => self.get_openapi_link(next, Some(include)).await,
            None => {
                // The initial search query (countryCode + sessionId + include)
                // is rebuilt from the selected token's metadata snapshot for
                // every attempt, including the retry after a 401 refresh.
                self.get_openapi_with_query("/searchResults", |auth| {
                    let mut params: Vec<(&str, String)> = vec![("filter[query]", query.to_owned())];
                    if let Some(session) = &auth.session_id {
                        params.push(("sessionId", session.clone()));
                    }
                    params.push(("include", include.to_owned()));
                    auth.openapi_query(&params)
                })
                .await
            }
        }
    }

    pub async fn search_tracks(
        &self,
        query: &str,
        next: Option<&str>,
    ) -> Result<SearchPage<Track>, ApiError> {
        let fallback = continuation_path(next);
        let resp = self
            .search_request(query, next, "tracks.albums.coverArt,tracks.artists")
            .await?;
        Ok(parse_search_tracks_page(&resp, fallback.as_deref()))
    }

    pub async fn search_albums(
        &self,
        query: &str,
        next: Option<&str>,
    ) -> Result<SearchPage<Album>, ApiError> {
        let fallback = continuation_path(next);
        let resp = self.search_request(query, next, "albums.artists").await?;
        Ok(parse_search_albums_page(&resp, fallback.as_deref()))
    }

    pub async fn search_artists(
        &self,
        query: &str,
        next: Option<&str>,
    ) -> Result<SearchPage<Artist>, ApiError> {
        let fallback = continuation_path(next);
        let resp = self
            .search_request(query, next, "artists.profileArt")
            .await?;
        Ok(parse_search_artists_page(&resp, fallback.as_deref()))
    }

    pub async fn search_playlists(
        &self,
        query: &str,
        next: Option<&str>,
    ) -> Result<SearchPage<Playlist>, ApiError> {
        let fallback = continuation_path(next);
        let resp = self.search_request(query, next, "playlists").await?;
        Ok(parse_search_playlists_page(&resp, fallback.as_deref()))
    }
}

#[cfg(test)]
mod tests {
    use super::parse_search_playlists_page;
    use crate::api::test_support::*;
    use serde_json::json;
    use wiremock::matchers::{method, path, query_param};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    const SEARCH_TRACKS: &str = r#"{
      "data": [{
        "id": "2Lem3lJg",
        "type": "searchResults",
        "attributes": { "totalNumberOfResults": 42 },
        "relationships": {
          "tracks": {
            "data": [
              {"id": "431291038", "type": "tracks"},
              {"id": "60258234", "type": "tracks"}
            ],
            "links": {"next": "/searchResults/2Lem3lJg/relationships/tracks?countryCode=US&page%5Bcursor%5D=trk-next&include=tracks.albums.coverArt,tracks.artists"}
          }
        }
      }],
      "included": [
        {"id": "60258234", "type": "tracks",
         "attributes": {"title": "One More Time", "duration": "PT5M20S", "mediaTags": ["HIRES_LOSSLESS", "LOSSLESS"], "album": {"title": "Discovery"}},
         "relationships": {"artists": {"data": [{"id": "8847", "type": "artists"}]}, "albums": {"data": [{"id": "55", "type": "albums"}]}}},
        {"id": "431291038", "type": "tracks",
         "attributes": {"title": "Get Lucky", "duration": "PT6M9S", "mediaTags": ["LOSSLESS"], "trackNumber": 8, "album": {"title": "Random Access Memories"}},
         "relationships": {"artists": {"data": [{"id": "8847", "type": "artists"}, {"id": "555", "type": "artists"}]}, "albums": {"data": [{"id": "20115556", "type": "albums"}]}}},
        {"id": "8847", "type": "artists", "attributes": {"name": "Daft Punk"}},
        {"id": "555", "type": "artists", "attributes": {"name": "Pharrell Williams"}},
        {"id": "55", "type": "albums", "attributes": {"title": "Discovery"},
         "relationships": {"coverArt": {"data": [{"id": "art-55", "type": "artworks"}]}}},
        {"id": "20115556", "type": "albums", "attributes": {"title": "Random Access Memories"},
         "relationships": {"coverArt": {"data": [{"id": "art-ram", "type": "artworks"}]}}},
        {"id": "art-55", "type": "artworks", "attributes": {"mediaType": "IMAGE",
          "files": [{"href": "https://resources.tidal.com/images/search-55/320x320.jpg", "meta": {"width": 320, "height": 320}}]}},
        {"id": "art-ram", "type": "artworks", "attributes": {"mediaType": "IMAGE",
          "files": [{"href": "https://resources.tidal.com/images/search-ram/320x320.jpg", "meta": {"width": 320, "height": 320}}]}}
      ]
    }"#;

    /// Trimmed from a live `/searchResults?include=albums.artists` response. The
    /// `included` array is not in result order — the relationship data is.
    const SEARCH_ALBUMS: &str = r#"{
      "data": [{
        "id": "2Lem3lJg",
        "type": "searchResults",
        "attributes": { "totalNumberOfResults": 7 },
        "relationships": {
          "albums": {
            "data": [
              {"id": "20115556", "type": "albums"},
              {"id": "191871116", "type": "albums"}
            ],
            "links": {"next": "/searchResults/2Lem3lJg/relationships/albums?countryCode=US&page%5Bcursor%5D=3nI1Esi"}
          }
        }
      }],
      "included": [
        {"id": "191871116", "type": "albums",
         "attributes": {"title": "Random Access Memories (R.A.M)", "albumType": "EP", "numberOfItems": 4, "releaseDate": "2021-07-22", "mediaTags": ["LOSSLESS"]},
         "relationships": {"artists": {"data": [{"id": "27300885", "type": "artists"}]}}},
        {"id": "20115556", "type": "albums",
         "attributes": {"title": "Random Access Memories", "albumType": "ALBUM", "numberOfItems": 13, "releaseDate": "2013-05-20", "mediaTags": ["HIRES_LOSSLESS", "LOSSLESS"]},
         "relationships": {"artists": {"data": [{"id": "8847", "type": "artists"}]},
                           "coverArt": {"data": [{"id": "search-art-not-included", "type": "artworks"}]}}},
        {"id": "27300885", "type": "artists", "attributes": {"name": "Lambda Musique"}},
        {"id": "8847", "type": "artists", "attributes": {"name": "Daft Punk"}}
      ]
    }"#;

    /// A cursor page from `/searchResults/{id}/relationships/albums`: the rows sit
    /// flat in `data` and the next link moves to top-level `links`.
    const SEARCH_ALBUMS_CURSOR: &str = r#"{
      "data": [{"id": "60258234", "type": "albums"}],
      "links": {"next": "/searchResults/2Lem3lJg/relationships/albums?countryCode=US&page%5Bcursor%5D=3nI1F0y"},
      "included": [
        {"id": "60258234", "type": "albums",
         "attributes": {"title": "Discovery", "numberOfItems": 14, "mediaTags": ["LOSSLESS"]},
         "relationships": {"artists": {"data": [{"id": "8847", "type": "artists"}]}}},
        {"id": "8847", "type": "artists", "attributes": {"name": "Daft Punk"}}
      ]
    }"#;

    const SEARCH_ARTISTS: &str = r#"{
      "data": [{
        "id": "2Lem3lJg",
        "type": "searchResults",
        "attributes": { "totalNumberOfResults": 2 },
        "relationships": {
          "artists": {
            "data": [
              {"id": "8847", "type": "artists"},
              {"id": "27300885", "type": "artists"}
            ],
            "links": {"next": "/searchResults/2Lem3lJg/relationships/artists?countryCode=US&page%5Bcursor%5D=art-next&include=artists.profileArt"}
          }
        }
      }],
      "included": [
        {"id": "8847", "type": "artists", "attributes": {"name": "Daft Punk"},
         "relationships": {"profileArt": {"data": [{"id": "art-dp", "type": "artworks"}]}}},
        {"id": "27300885", "type": "artists", "attributes": {"name": "Lambda Musique"}},
        {"id": "art-dp", "type": "artworks", "attributes": {"mediaType": "IMAGE",
          "files": [{"href": "https://resources.tidal.com/images/dp/320x320.jpg", "meta": {"width": 320, "height": 320}}]}}
      ]
    }"#;

    const SEARCH_PLAYLISTS: &str = r#"{
      "data": [{
        "id": "2Lem3lJg",
        "type": "searchResults",
        "attributes": { "totalNumberOfResults": 3 },
        "relationships": {
          "playlists": {
            "data": [
              {"id": "pl-1", "type": "playlists"},
              {"id": "pl-2", "type": "playlists"}
            ],
            "links": {"next": "/searchResults/2Lem3lJg/relationships/playlists?countryCode=US&page%5Bcursor%5D=pl-next&include=playlists"}
          }
        }
      }],
      "included": [
        {"id": "pl-1", "type": "playlists",
         "attributes": {"name": "Daft Punk Essentials", "numberOfTrackItems": 50, "numberOfItems": 51, "description": "The best of", "playlistType": "EDITORIAL"}},
        {"id": "pl-2", "type": "playlists",
         "attributes": {"name": "French Touch", "numberOfItems": 40, "playlistType": "USER"}}
      ]
    }"#;

    #[tokio::test]
    async fn search_tracks_albums_artists_playlists_parse_with_next_cursor() {
        let server = MockServer::start().await;

        // Each search type requests a different include; mount one mock per type.
        Mock::given(method("GET"))
            .and(path("/v2/searchResults"))
            .and(query_param(
                "include",
                "tracks.albums.coverArt,tracks.artists",
            ))
            .respond_with(ResponseTemplate::new(200).set_body_json(fixture(SEARCH_TRACKS)))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/v2/searchResults"))
            .and(query_param("include", "albums.artists"))
            .respond_with(ResponseTemplate::new(200).set_body_json(fixture(SEARCH_ALBUMS)))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/v2/searchResults"))
            .and(query_param("include", "artists.profileArt"))
            .respond_with(ResponseTemplate::new(200).set_body_json(fixture(SEARCH_ARTISTS)))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/v2/searchResults"))
            .and(query_param("include", "playlists"))
            .respond_with(ResponseTemplate::new(200).set_body_json(fixture(SEARCH_PLAYLISTS)))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/v2/searchResults/2Lem3lJg/relationships/albums"))
            .and(query_param("countryCode", "US"))
            .and(query_param("page[cursor]", "3nI1Esi"))
            .and(query_param("include", "albums.artists"))
            .respond_with(ResponseTemplate::new(200).set_body_json(fixture(SEARCH_ALBUMS_CURSOR)))
            .expect(1)
            .mount(&server)
            .await;

        let (client, _rx) = test_client(&server);

        // Tracks: relationship order wins over included order.
        let tracks = client
            .search_tracks("daft punk", None)
            .await
            .expect("tracks search should parse");
        assert_eq!(tracks.total, Some(42));
        assert_eq!(
            tracks.next.as_deref(),
            Some(
                "/searchResults/2Lem3lJg/relationships/tracks?countryCode=US&page%5Bcursor%5D=trk-next&include=tracks.albums.coverArt,tracks.artists"
            )
        );
        assert_eq!(
            tracks.items.iter().map(|t| t.id).collect::<Vec<_>>(),
            [431291038, 60258234]
        );
        assert_eq!(tracks.items[0].title, "Get Lucky");
        assert_eq!(tracks.items[0].duration, 369);
        assert_eq!(
            tracks.items[0].artist_names(),
            "Daft Punk, Pharrell Williams"
        );
        assert_eq!(tracks.items[0].album_id(), Some(20115556));
        assert_eq!(tracks.items[0].album_title(), "Random Access Memories");
        assert_eq!(
            tracks.items[0].cover(),
            Some("https://resources.tidal.com/images/search-ram/320x320.jpg"),
            "search tracks resolve album covers from nested albums.coverArt"
        );
        assert_eq!(tracks.items[0].quality_badge(), Some("HI-FI"));
        assert_eq!(tracks.items[0].track_number, Some(8));
        assert_eq!(tracks.items[1].title, "One More Time");
        assert_eq!(tracks.items[1].album_title(), "Discovery");
        assert_eq!(
            tracks.items[1].cover(),
            Some("https://resources.tidal.com/images/search-55/320x320.jpg")
        );
        assert_eq!(tracks.items[1].duration, 320);
        assert_eq!(tracks.items[1].album_id(), Some(55));
        assert_eq!(tracks.items[1].album_title(), "Discovery");
        assert_eq!(tracks.items[1].quality_badge(), Some("MAX"));

        // Albums initial page.
        let albums = client
            .search_albums("daft punk", None)
            .await
            .expect("albums search should parse");
        assert_eq!(albums.total, Some(7));
        assert_eq!(
            albums.next.as_deref(),
            Some(
                "/searchResults/2Lem3lJg/relationships/albums?countryCode=US&page%5Bcursor%5D=3nI1Esi"
            )
        );
        assert_eq!(
            albums
                .items
                .iter()
                .map(|a| a.title.as_str())
                .collect::<Vec<_>>(),
            ["Random Access Memories", "Random Access Memories (R.A.M)"]
        );
        assert_eq!(albums.items[0].id, 20115556);
        assert_eq!(albums.items[0].artist_name(), "Daft Punk");
        assert_eq!(albums.items[0].number_of_tracks, Some(13));
        assert_eq!(albums.items[0].release_date.as_deref(), Some("2013-05-20"));
        assert_eq!(albums.items[0].album_type.as_deref(), Some("ALBUM"));
        assert_eq!(albums.items[0].quality_badge(), Some("MAX"));
        assert_eq!(
            albums.items[0].cover, None,
            "search does not include artworks; a coverArt relationship must not leak a raw artwork id"
        );
        assert_eq!(albums.items[1].id, 191871116);
        assert_eq!(albums.items[1].artist_name(), "Lambda Musique");
        assert_eq!(albums.items[1].album_type.as_deref(), Some("EP"));
        assert_eq!(albums.items[1].quality_badge(), Some("HI-FI"));

        // Albums cursor page via the returned next cursor.
        let albums_next = client
            .search_albums("daft punk", albums.next.as_deref())
            .await
            .expect("albums cursor page should parse");
        assert_eq!(albums_next.total, None);
        assert_eq!(
            albums_next.next.as_deref(),
            Some(
                "/searchResults/2Lem3lJg/relationships/albums?countryCode=US&page%5Bcursor%5D=3nI1F0y"
            )
        );
        assert_eq!(albums_next.items.len(), 1);
        assert_eq!(albums_next.items[0].id, 60258234);
        assert_eq!(albums_next.items[0].title, "Discovery");
        assert_eq!(albums_next.items[0].artist_name(), "Daft Punk");
        assert_eq!(albums_next.items[0].quality_badge(), Some("HI-FI"));

        // Artists.
        let artists = client
            .search_artists("daft punk", None)
            .await
            .expect("artists search should parse");
        assert_eq!(artists.total, Some(2));
        assert_eq!(
            artists.next.as_deref(),
            Some(
                "/searchResults/2Lem3lJg/relationships/artists?countryCode=US&page%5Bcursor%5D=art-next&include=artists.profileArt"
            )
        );
        assert_eq!(
            artists.items.iter().map(|a| a.id).collect::<Vec<_>>(),
            [8847, 27300885]
        );
        assert_eq!(artists.items[0].name, "Daft Punk");
        assert_eq!(
            artists.items[0].picture.as_deref(),
            Some("https://resources.tidal.com/images/dp/320x320.jpg")
        );
        assert_eq!(artists.items[1].name, "Lambda Musique");
        assert_eq!(artists.items[1].picture, None);

        // Playlists.
        let playlists = client
            .search_playlists("daft punk", None)
            .await
            .expect("playlists search should parse");
        assert_eq!(playlists.total, Some(3));
        assert_eq!(
            playlists.next.as_deref(),
            Some(
                "/searchResults/2Lem3lJg/relationships/playlists?countryCode=US&page%5Bcursor%5D=pl-next&include=playlists"
            )
        );
        assert_eq!(
            playlists
                .items
                .iter()
                .map(|p| p.uuid.as_str())
                .collect::<Vec<_>>(),
            ["pl-1", "pl-2"]
        );
        assert_eq!(playlists.items[0].title, "Daft Punk Essentials");
        assert_eq!(
            playlists.items[0].number_of_tracks,
            Some(50),
            "numberOfTrackItems wins over numberOfItems (which counts videos)"
        );
        assert_eq!(
            playlists.items[0].description.as_deref(),
            Some("The best of")
        );
        assert_eq!(
            playlists.items[0].playlist_type.as_deref(),
            Some("EDITORIAL")
        );
        assert_eq!(playlists.items[0].cover, None);
        assert_eq!(playlists.items[1].title, "French Touch");
        assert_eq!(playlists.items[1].number_of_tracks, Some(40));
        assert_eq!(playlists.items[1].description, None);
        assert_eq!(playlists.items[1].playlist_type.as_deref(), Some("USER"));

        let initial = requests_to(&server, "/v2/searchResults").await;
        assert_eq!(initial.len(), 4);
        for request in &initial {
            let pairs = query_pairs(request);
            assert_eq!(query_values(request, "countryCode"), ["US"]);
            assert_eq!(query_values(request, "filter[query]"), ["daft punk"]);
            assert_eq!(query_values(request, "sessionId"), ["sess"]);
            assert_eq!(pairs[0], ("countryCode".to_owned(), "US".to_owned()));
        }
        let includes: Vec<String> = initial
            .iter()
            .flat_map(|request| query_values(request, "include"))
            .collect();
        assert_eq!(
            includes,
            [
                "tracks.albums.coverArt,tracks.artists",
                "albums.artists",
                "artists.profileArt",
                "playlists"
            ]
        );

        let cursor_requests =
            requests_to(&server, "/v2/searchResults/2Lem3lJg/relationships/albums").await;
        assert_eq!(cursor_requests.len(), 1);
        assert_eq!(
            query_pairs(&cursor_requests[0]),
            vec![
                ("countryCode".to_owned(), "US".to_owned()),
                ("page[cursor]".to_owned(), "3nI1Esi".to_owned()),
                ("include".to_owned(), "albums.artists".to_owned()),
            ]
        );
    }

    #[tokio::test]
    async fn search_cursor_only_continuations_keep_relationship_path() {
        let server = MockServer::start().await;
        const INITIAL: &str = r#"{
          "data": [{
            "id": "2Lem3lJg", "type": "searchResults",
            "attributes": { "totalNumberOfResults": 5 },
            "relationships": { "albums": {
              "data": [ {"id": "20115556", "type": "albums"} ],
              "links": { "meta": { "nextCursor": "cur/1+=" } }
            } }
          }],
          "included": [
            {"id": "20115556", "type": "albums",
             "attributes": {"title": "Random Access Memories", "numberOfItems": 13},
             "relationships": {"artists": {"data": [{"id": "8847", "type": "artists"}]}}},
            {"id": "8847", "type": "artists", "attributes": {"name": "Daft Punk"}}
          ]
        }"#;
        const NEXT: &str = r#"{
          "data": [ {"id": "60258234", "type": "albums"} ],
          "links": { "meta": { "nextCursor": "next/2" } },
          "included": [
            {"id": "60258234", "type": "albums",
             "attributes": {"title": "Discovery", "numberOfItems": 14},
             "relationships": {"artists": {"data": [{"id": "8847", "type": "artists"}]}}},
            {"id": "8847", "type": "artists", "attributes": {"name": "Daft Punk"}}
          ]
        }"#;
        Mock::given(method("GET"))
            .and(path("/v2/searchResults"))
            .and(query_param("countryCode", "US"))
            .and(query_param("filter[query]", "daft punk"))
            .and(query_param("include", "albums.artists"))
            .respond_with(ResponseTemplate::new(200).set_body_json(fixture(INITIAL)))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/v2/searchResults/2Lem3lJg/relationships/albums"))
            .and(query_param("countryCode", "US"))
            .and(query_param("page[cursor]", "cur/1+="))
            .and(query_param("include", "albums.artists"))
            .respond_with(ResponseTemplate::new(200).set_body_json(fixture(NEXT)))
            .expect(1)
            .mount(&server)
            .await;

        let (client, _rx) = test_client(&server);

        let first = client
            .search_albums("daft punk", None)
            .await
            .expect("initial search page");
        assert_eq!(first.total, Some(5));
        assert_eq!(
            first.next.as_deref(),
            Some("/searchResults/2Lem3lJg/relationships/albums?page%5Bcursor%5D=cur%2F1%2B%3D"),
            "cursor-only initial response keeps the relationship route"
        );

        let second = client
            .search_albums("daft punk", first.next.as_deref())
            .await
            .expect("cursor page");
        assert_eq!(second.items.len(), 1);
        assert_eq!(second.items[0].title, "Discovery");
        assert_eq!(
            second.next.as_deref(),
            Some("/searchResults/2Lem3lJg/relationships/albums?page%5Bcursor%5D=next%2F2"),
            "cursor-only relationship page keeps search id and category instead of falling back to /searchResults"
        );

        assert_eq!(
            requests_to(&server, "/v2/searchResults").await.len(),
            1,
            "the initial /searchResults route is not called again without filter[query]"
        );
        assert_eq!(
            requests_to(&server, "/v2/searchResults/2Lem3lJg/relationships/albums")
                .await
                .len(),
            1
        );
    }

    #[test]
    fn search_playlist_track_count_handles_track_items_and_fallbacks() {
        let page = parse_search_playlists_page(
            &json!({
                "data": [{
                    "id": "sr", "type": "searchResults",
                    "relationships": { "playlists": { "data": [
                        {"id": "p1", "type": "playlists"},
                        {"id": "p2", "type": "playlists"}
                    ] } }
                }],
                "included": [
                    {"id": "p1", "type": "playlists",
                     "attributes": {"name": "A", "numberOfTrackItems": 12, "numberOfItems": 13}},
                    {"id": "p2", "type": "playlists",
                     "attributes": {"name": "B", "numberOfTracks": 7}}
                ]
            }),
            None,
        );
        assert_eq!(page.items[0].number_of_tracks, Some(12));
        assert_eq!(page.items[1].number_of_tracks, Some(7));
    }
}
