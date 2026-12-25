//! User playlists, their tracks and ownership detection.

use std::collections::HashSet;

use serde_json::Value;

use super::*;

/// Parses a relationship items page (`/…/relationships/items`, `data` is an
/// array of refs carrying `meta.itemId`) into tracks. Used for playlist cursor
/// pages and artist top tracks.
pub(super) fn parse_track_relationship_items(resp: &Value) -> Vec<Track> {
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
        track.playlist_item_id = item_ref
            .pointer("/meta/itemId")
            .and_then(Value::as_str)
            .map(str::to_owned);
        track.added_at = item_ref
            .pointer("/meta/addedAt")
            .and_then(Value::as_str)
            .map(str::to_owned);
        fill_track_album_metadata(&mut track, &album_map, &artwork_map);
        tracks.push(track);
    }
    tracks
}

/// Converts a parsed next-page reference into the continuation link returned in
/// [`PlaylistPage::next`]. Server links are normalized to a leading slash and
/// cursor-only responses are wrapped as playlist relationship links, so every
/// returned value is a link the caller passes back unchanged.
fn playlist_page_next(resp: &Value, uuid_hint: Option<&str>) -> Option<String> {
    match parse_next_page(resp, Some("items"))? {
        NextPage::Link(link) => {
            let trimmed = link.trim();
            if trimmed.starts_with("http://")
                || trimmed.starts_with("https://")
                || trimmed.starts_with('/')
            {
                Some(trimmed.to_owned())
            } else {
                Some(format!("/{}", trimmed.trim_start_matches('/')))
            }
        }
        NextPage::Cursor(cursor) => {
            let uuid = uuid_hint?;
            Some(format!(
                "/playlists/{uuid}/relationships/items?page%5Bcursor%5D={}",
                encode_query_value(&cursor)
            ))
        }
    }
}

/// Parses a playlist response (`data` object with `relationships.items.data`)
/// or a relationship items page (`data` array) into a [`PlaylistPage`].
pub(super) fn parse_playlist_page(resp: &Value, uuid_hint: Option<&str>) -> PlaylistPage {
    let data_obj = resp.get("data").filter(|data| data.is_object());
    let artwork_map = build_included_map(resp, "artworks");
    let description = data_obj
        .and_then(|data| data.pointer("/attributes/description"))
        .and_then(Value::as_str)
        .map(str::to_owned);
    let cover = data_obj.and_then(|data| resolve_cover_art(data, &artwork_map));

    let refs: Vec<&Value> = data_obj
        .and_then(|data| {
            data.pointer("/relationships/items/data")
                .and_then(Value::as_array)
        })
        .or_else(|| resp.get("data").and_then(Value::as_array))
        .map(|refs| refs.iter().collect())
        .unwrap_or_default();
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
        track.playlist_item_id = item_ref
            .pointer("/meta/itemId")
            .and_then(Value::as_str)
            .map(str::to_owned);
        track.added_at = item_ref
            .pointer("/meta/addedAt")
            .and_then(Value::as_str)
            .map(str::to_owned);
        fill_track_album_metadata(&mut track, &album_map, &artwork_map);
        tracks.push(track);
    }
    let total = data_obj
        .and_then(|data| value_u32(data.pointer("/attributes/numberOfItems")))
        .or_else(|| value_u32(resp.pointer("/meta/totalNumberOfItems")))
        .unwrap_or(tracks.len() as u32);
    let next = playlist_page_next(resp, uuid_hint);
    PlaylistPage {
        tracks,
        total,
        next,
        description,
        cover,
    }
}

/// Parses `GET /playlists/{uuid}` metadata into a [`Playlist`].
fn parse_playlist(resp: &Value, fallback_uuid: &str) -> Playlist {
    let data = resp.get("data").filter(|data| data.is_object());
    let uuid = data
        .and_then(|data| data.get("id"))
        .and_then(Value::as_str)
        .unwrap_or(fallback_uuid)
        .to_owned();
    let artwork_map = build_included_map(resp, "artworks");
    let Some(data) = data else {
        return Playlist {
            uuid,
            ..Playlist::default()
        };
    };
    let empty = serde_json::Map::new();
    let attrs = data
        .get("attributes")
        .and_then(Value::as_object)
        .unwrap_or(&empty);
    Playlist {
        uuid,
        title: attrs
            .get("name")
            .or_else(|| attrs.get("title"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned(),
        number_of_tracks: playlist_track_count(attrs),
        description: attrs
            .get("description")
            .and_then(Value::as_str)
            .map(str::to_owned),
        cover: resolve_cover_art(data, &artwork_map),
        added_at: attrs
            .get("addedAt")
            .and_then(Value::as_str)
            .map(str::to_owned),
        playlist_type: attrs
            .get("playlistType")
            .and_then(Value::as_str)
            .map(str::to_owned),
    }
}

/// Parses one page of `/userCollectionPlaylists/me/relationships/items`:
/// refs carry `meta.addedAt`, attributes come from `included` playlists.
fn parse_user_playlists_page(resp: &Value) -> (Vec<Playlist>, Option<NextPage>) {
    let playlist_map = build_included_map(resp, "playlists");
    let artwork_map = build_included_map(resp, "artworks");
    let mut playlists = Vec::new();
    if let Some(refs) = resp.get("data").and_then(Value::as_array) {
        for item_ref in refs {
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
            playlists.push(Playlist {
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
                added_at: item_ref
                    .pointer("/meta/addedAt")
                    .and_then(Value::as_str)
                    .map(str::to_owned),
                playlist_type: attrs
                    .get("playlistType")
                    .and_then(Value::as_str)
                    .map(str::to_owned),
            });
        }
    }
    (playlists, parse_next_page(resp, None))
}

/// Parses one page of `GET /playlists?filter[owners.id]=me`.
fn parse_owned_ids_page(resp: &Value) -> (Vec<String>, Option<NextPage>) {
    let ids = resp
        .get("data")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(|item| item.get("id").and_then(Value::as_str).map(str::to_owned))
                .collect()
        })
        .unwrap_or_default();
    (ids, parse_next_page(resp, None))
}

/// Parses the `POST /playlists` response into the newly created playlist.
/// The create response carries no item count, so a fresh playlist reports 0.
fn parse_created_playlist(resp: &Value) -> Result<Playlist, ApiError> {
    let Some(data) = resp.get("data").filter(|data| data.is_object()) else {
        return Err(ApiError::Transport(
            "invalid response: created playlist missing data".to_owned(),
        ));
    };
    let Some(uuid) = data
        .get("id")
        .and_then(Value::as_str)
        .filter(|uuid| !uuid.trim().is_empty())
    else {
        return Err(ApiError::Transport(
            "invalid response: created playlist missing a usable UUID".to_owned(),
        ));
    };
    let attrs = data.get("attributes");
    let text = |key: &str| {
        attrs
            .and_then(|attrs| attrs.get(key))
            .and_then(Value::as_str)
            .map(str::to_owned)
    };
    Ok(Playlist {
        uuid: uuid.to_owned(),
        title: text("name").unwrap_or_default(),
        number_of_tracks: Some(0),
        description: text("description"),
        cover: None,
        // Stands in for the collection's addedAt so "last added" sorts it first.
        added_at: text("createdAt"),
        playlist_type: text("playlistType"),
    })
}

/// Reads the outcome of a single-track add. `skipped` is checked first because
/// Tidal answers 200 whether or not it accepted the track.
fn parse_add_outcome(resp: &Value) -> Result<AddOutcome, ApiError> {
    // A confirmed skip requires an object entry; null/scalar entries do not
    // prove Tidal skipped anything. A valid object with no reason falls back
    // to UNKNOWN.
    if let Some(skipped) = resp
        .pointer("/meta/skipped")
        .and_then(Value::as_array)
        .and_then(|skipped| skipped.iter().find(|entry| entry.is_object()))
    {
        let reason = skipped
            .get("reason")
            .and_then(Value::as_str)
            .unwrap_or("UNKNOWN");
        return Ok(AddOutcome::Skipped {
            reason: reason.to_owned(),
        });
    }
    // Only a nonblank itemId confirms the add; keep the original string
    // (including any surrounding spaces) as returned by Tidal.
    match resp
        .pointer("/data/0/meta/itemId")
        .and_then(Value::as_str)
        .filter(|item_id| !item_id.trim().is_empty())
    {
        Some(item_id) => Ok(AddOutcome::Added {
            item_id: item_id.to_owned(),
        }),
        None => Err(ApiError::Transport(
            "invalid response: add to playlist carries neither a usable itemId nor a skipped entry"
                .to_owned(),
        )),
    }
}

fn remove_item_body(track_id: u64, item_id: &str) -> Value {
    serde_json::json!({"data": [{"id": track_id.to_string(), "type": "tracks",
        "meta": {"itemId": item_id}}]})
}

/// Move-to-end omits the whole top-level `meta`, the form verified live.
///
/// The body is a relative placement (`positionBefore`), not a concurrency
/// precondition: success only means Tidal applied it against Tidal's current
/// order, not that the caller's snapshot order was preserved.
fn move_body(track_id: u64, item_id: &str, before: Option<&str>) -> Value {
    let mut body = serde_json::json!({"data": [{"id": track_id.to_string(), "type": "tracks",
        "meta": {"itemId": item_id}}]});
    if let Some(before) = before {
        body["meta"] = serde_json::json!({"positionBefore": before});
    }
    body
}

fn rename_body(uuid: &str, name: &str) -> Value {
    serde_json::json!({"data": {"id": uuid, "type": "playlists", "attributes": {"name": name}}})
}

const CREATE_PLAYLIST_GUIDANCE: (&str, &str) =
    ("create_playlist", "refresh playlists before retrying");
const ADD_TO_PLAYLIST_GUIDANCE: (&str, &str) = (
    "add_to_playlist",
    "refresh the playlist's items before retrying",
);
const RENAME_PLAYLIST_GUIDANCE: (&str, &str) =
    ("rename_playlist", "refresh playlists before retrying");
const DELETE_PLAYLIST_GUIDANCE: (&str, &str) =
    ("delete_playlist", "refresh playlists before retrying");
const SET_PLAYLIST_SAVED_GUIDANCE: (&str, &str) =
    ("set_playlist_saved", "refresh playlists before retrying");
const REMOVE_FROM_PLAYLIST_GUIDANCE: (&str, &str) = (
    "remove_from_playlist",
    "refresh the playlist's items before retrying",
);
const MOVE_IN_PLAYLIST_GUIDANCE: (&str, &str) = (
    "move_in_playlist",
    "refresh the playlist's items before retrying",
);

impl ApiClient {
    /// Drains every page of the user's playlist collection (owned + followed).
    pub async fn get_user_playlists(&self) -> Result<Vec<Playlist>, ApiError> {
        let params = [("include", "items.coverArt".to_owned())];
        self.fetch_openapi_all(
            "/userCollectionPlaylists/me/relationships/items",
            &params,
            Some("items.coverArt"),
            parse_user_playlists_page,
        )
        .await
    }

    /// The only reliable ownership signal: `GET /playlists?filter[owners.id]=me`,
    /// draining every cursor page.
    pub async fn get_owned_playlist_ids(&self) -> Result<HashSet<String>, ApiError> {
        let params = [("filter[owners.id]", "me".to_owned())];
        let ids = self
            .fetch_openapi_all("/playlists", &params, None, parse_owned_ids_page)
            .await?;
        Ok(ids.into_iter().collect())
    }

    pub async fn get_playlist(&self, uuid: &str) -> Result<Playlist, ApiError> {
        let resp: Value = self
            .get_openapi(
                &format!("/playlists/{uuid}"),
                &[("include", "coverArt".to_owned())],
            )
            .await?;
        Ok(parse_playlist(&resp, uuid))
    }

    /// Fetches one page of a playlist's tracks.
    ///
    /// `next` must be `None` for the first page, or the exact value previously
    /// returned in [`PlaylistPage::next`] passed back unchanged. It is always
    /// treated as a continuation link (cursor-only responses are already
    /// wrapped as playlist relationship links by the parser); raw cursors are
    /// never accepted in this argument.
    pub async fn get_playlist_tracks(
        &self,
        uuid: &str,
        next: Option<&str>,
    ) -> Result<PlaylistPage, ApiError> {
        let resp: Value = match next {
            Some(next) => {
                self.get_openapi_link(next, Some("items.artists,items.albums.coverArt"))
                    .await?
            }
            None => {
                self.get_openapi(
                    &format!("/playlists/{uuid}"),
                    &[(
                        "include",
                        "items.artists,items.albums.coverArt,coverArt".to_owned(),
                    )],
                )
                .await?
            }
        };
        Ok(parse_playlist_page(&resp, Some(uuid)))
    }

    /// Creates a new playlist and returns it.
    ///
    /// Tidal commits the playlist under the account's ownership and there is
    /// no operation key tying a retry to the first create, so callers must
    /// treat certain errors as **"maybe created"**: if Tidal accepted the
    /// create but acknowledged it without a usable UUID, the error is
    /// [`ApiError::Api`] saying the playlist may have been created; if the
    /// request may have reached Tidal but no usable response arrived (a
    /// post-send transport failure, a 3xx redirect that is not followed, or a
    /// 5xx/429 answer), the error carries unknown-outcome guidance. Redirects
    /// are never auto-followed/replayed. In every such case, refresh/reload
    /// the user's playlists to recover the playlist instead of automatically
    /// retrying the create. Definitive direct 4xx rejections (other than 401,
    /// handled by the core refresh) stay ordinary errors.
    pub async fn create_playlist(&self, name: &str) -> Result<Playlist, ApiError> {
        let (operation, recovery) = CREATE_PLAYLIST_GUIDANCE;
        let body = serde_json::json!({"data": {"type": "playlists", "attributes": {
            "name": name, "description": "", "accessType": "UNLISTED"
        }}});
        let (status, text) = match self
            .send_openapi_raw(Method::POST, "/playlists", Some(&body))
            .await
        {
            Ok(result) => result,
            Err(SendFailure::NotSent(err) | SendFailure::RefreshFailed(err)) => {
                return Err(maybe_committed_http_failure(operation, recovery, err));
            }
            Err(SendFailure::OutcomeUnknown(detail)) => {
                return Err(outcome_unknown_transport(operation, recovery, &detail));
            }
        };
        let created = serde_json::from_str::<Value>(&text)
            .ok()
            .and_then(|resp| parse_created_playlist(&resp).ok());
        match created {
            Some(playlist) => {
                tracing::debug!("created playlist {}", playlist.uuid);
                Ok(playlist)
            }
            None => Err(unconfirmed_success(
                operation,
                recovery,
                status,
                "created the playlist but returned no UUID",
            )),
        }
    }

    /// Renames a playlist.
    ///
    /// A post-send transport failure, a 3xx redirect that is not followed, a
    /// 5xx/429 answer, or an unreadable 2xx body is surfaced as
    /// an outcome-unknown error: the rename may already have been applied, so
    /// callers must reload the playlists before retrying (Task 16 does this).
    /// A definite pre-send connect failure stays plain [`ApiError::Transport`];
    /// direct 4xx rejections stay ordinary [`ApiError::Api`] errors.
    pub async fn rename_playlist(&self, uuid: &str, name: &str) -> Result<(), ApiError> {
        self.send_mutation_raw(
            Method::PATCH,
            &format!("/playlists/{uuid}"),
            Some(&rename_body(uuid, name)),
            RENAME_PLAYLIST_GUIDANCE,
        )
        .await?;
        tracing::debug!("renamed playlist {uuid}");
        Ok(())
    }

    /// Deletes a playlist. Sent with no body, matching the form verified
    /// against the live API.
    ///
    /// Outcome-unknown errors (lost/truncated response, a 3xx redirect that
    /// is not followed, 5xx/429) mean the playlist may already have been
    /// deleted: refresh the playlists before retrying (Task 16 reconciles). A
    /// definite pre-send connect failure stays plain [`ApiError::Transport`];
    /// direct 4xx rejections stay ordinary [`ApiError::Api`] errors.
    pub async fn delete_playlist(&self, uuid: &str) -> Result<(), ApiError> {
        self.send_mutation_raw(
            Method::DELETE,
            &format!("/playlists/{uuid}"),
            None,
            DELETE_PLAYLIST_GUIDANCE,
        )
        .await?;
        tracing::debug!("deleted playlist {uuid}");
        Ok(())
    }

    /// Adds a track to a playlist.
    ///
    /// Tidal can commit the add without handing back the new item id, and
    /// doing the same add again is not a guaranteed no-op. Callers (Task 16)
    /// must treat the errors below as **"maybe added"** and reload/reconcile
    /// the playlist's items before offering a retry:
    /// - a 2xx response carrying neither a usable `itemId` nor a `skipped`
    ///   result → [`ApiError::Api`] saying the track may have been added;
    /// - a post-send transport failure, a 3xx redirect that is not followed,
    ///   or a 5xx/429 answer → outcome-unknown guidance telling the caller to
    ///   refresh the playlist's items before retrying.
    ///
    /// A direct connect failure with no redirect stays a plain
    /// [`ApiError::Transport`] (the request was never delivered), and a direct
    /// 401 gets the core single refresh and retry. Redirects are never
    /// auto-followed/replayed. Definitive 4xx rejections stay ordinary errors.
    pub async fn add_to_playlist(&self, uuid: &str, track_id: u64) -> Result<AddOutcome, ApiError> {
        let (operation, recovery) = ADD_TO_PLAYLIST_GUIDANCE;
        let body = serde_json::json!({"data": [{"id": track_id.to_string(), "type": "tracks"}]});
        let (status, text) = match self
            .send_openapi_raw(
                Method::POST,
                &format!("/playlists/{uuid}/relationships/items"),
                Some(&body),
            )
            .await
        {
            Ok(result) => result,
            Err(SendFailure::NotSent(err) | SendFailure::RefreshFailed(err)) => {
                return Err(maybe_committed_http_failure(operation, recovery, err));
            }
            Err(SendFailure::OutcomeUnknown(detail)) => {
                return Err(outcome_unknown_transport(operation, recovery, &detail));
            }
        };
        let outcome = serde_json::from_str::<Value>(&text)
            .ok()
            .and_then(|resp| parse_add_outcome(&resp).ok());
        let Some(outcome) = outcome else {
            return Err(unconfirmed_success(
                operation,
                recovery,
                status,
                "added the track but returned no item id",
            ));
        };
        match &outcome {
            AddOutcome::Added { item_id } => {
                tracing::debug!("added track {track_id} to playlist {uuid} as item {item_id}");
            }
            AddOutcome::Skipped { reason } => {
                tracing::warn!("Tidal skipped track {track_id} for playlist {uuid}: {reason}");
            }
        }
        Ok(outcome)
    }

    /// Removes an entry from a playlist.
    ///
    /// Outcome-unknown errors (lost/truncated response, a 3xx redirect that
    /// is not followed, 5xx/429) mean the entry may already have been removed:
    /// refresh the playlist's items before retrying (Task 16 reconciles). A
    /// definite pre-send connect failure stays plain [`ApiError::Transport`];
    /// direct 4xx rejections stay ordinary [`ApiError::Api`] errors.
    pub async fn remove_from_playlist(
        &self,
        uuid: &str,
        track_id: u64,
        item_id: &str,
    ) -> Result<(), ApiError> {
        self.send_mutation_raw(
            Method::DELETE,
            &format!("/playlists/{uuid}/relationships/items"),
            Some(&remove_item_body(track_id, item_id)),
            REMOVE_FROM_PLAYLIST_GUIDANCE,
        )
        .await?;
        tracing::debug!("removed item {item_id} (track {track_id}) from playlist {uuid}");
        Ok(())
    }

    /// Moves an entry before `before_item_id` (or to the end when `None`).
    ///
    /// The move is relative to Tidal's current order, which may have changed
    /// since the caller last fetched the playlist. Success only confirms Tidal
    /// applied the requested "before" relationship against its own order; it
    /// does not confirm the order the caller computed from an earlier
    /// snapshot. Callers (e.g. the playlist editor) must re-fetch the playlist
    /// after success and display that authoritative order instead of assuming
    /// the local snapshot was applied.
    ///
    /// Outcome-unknown errors (lost/truncated response, a 3xx redirect that
    /// is not followed, 5xx/429) mean the move may already have been applied:
    /// reload the playlist's items before retrying (Task 16 reconciles). A
    /// definite pre-send connect failure stays plain [`ApiError::Transport`];
    /// direct 4xx rejections stay ordinary [`ApiError::Api`] errors.
    pub async fn move_in_playlist(
        &self,
        uuid: &str,
        track_id: u64,
        item_id: &str,
        before_item_id: Option<&str>,
    ) -> Result<(), ApiError> {
        self.send_mutation_raw(
            Method::PATCH,
            &format!("/playlists/{uuid}/relationships/items"),
            Some(&move_body(track_id, item_id, before_item_id)),
            MOVE_IN_PLAYLIST_GUIDANCE,
        )
        .await?;
        tracing::debug!("moved item {item_id} in playlist {uuid} before {before_item_id:?}");
        Ok(())
    }

    /// Saves or unsaves a playlist in the user's collection.
    ///
    /// Outcome-unknown errors (lost/truncated response, a 3xx redirect that
    /// is not followed, 5xx/429) mean the change may already have been
    /// applied: refresh the playlists before retrying. A definite pre-send
    /// connect failure stays plain [`ApiError::Transport`]; direct 4xx
    /// rejections stay ordinary [`ApiError::Api`] errors.
    pub async fn set_playlist_saved(&self, uuid: &str, saved: bool) -> Result<(), ApiError> {
        let body = serde_json::json!({"data": [{"id": uuid, "type": "playlists"}]});
        let path = "/userCollectionPlaylists/me/relationships/items";
        let method = if saved { Method::POST } else { Method::DELETE };
        self.send_mutation_raw(method, path, Some(&body), SET_PLAYLIST_SAVED_GUIDANCE)
            .await?;
        if saved {
            tracing::debug!("saved playlist {uuid}");
        } else {
            tracing::debug!("unsaved playlist {uuid}");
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
        basic_auth, bearer_token, body_json, method, path, query_param, query_param_is_missing,
    };
    use wiremock::{Mock, MockServer, ResponseTemplate};

    const USER_PLAYLISTS_PAGE_1: &str = r#"{
      "data": [
        { "id": "uuid-mine", "type": "playlists", "meta": { "addedAt": "2026-05-01T10:00:00.000Z" } },
        { "id": "uuid-editorial", "type": "playlists", "meta": { "addedAt": "2026-04-20T09:00:00.000Z" } }
      ],
      "links": { "meta": { "nextCursor": "pl-2" } },
      "included": [
        { "id": "uuid-mine", "type": "playlists",
          "attributes": {
            "name": "Road Trip", "numberOfTrackItems": 12, "numberOfItems": 13,
            "playlistType": "USER", "description": "My jams"
          },
          "relationships": { "coverArt": { "data": [
            { "id": "art-pl", "type": "artworks" }
          ] } } },
        { "id": "uuid-editorial", "type": "playlists",
          "attributes": { "name": "Tidal Rising", "numberOfItems": 30, "playlistType": "EDITORIAL" } },
        { "id": "art-pl", "type": "artworks", "attributes": {
          "mediaType": "IMAGE",
          "files": [{ "href": "https://resources.tidal.com/images/pl/320x320.jpg",
                      "meta": { "width": 320, "height": 320 } }] } }
      ]
    }"#;

    const USER_PLAYLISTS_PAGE_2: &str = r#"{
      "data": [
        { "id": "uuid-mix", "type": "playlists", "meta": { "addedAt": "2026-03-01T00:00:00.000Z" } }
      ],
      "included": [
        { "id": "uuid-mix", "type": "playlists",
          "attributes": { "name": "My Mix 1", "numberOfTracks": 20, "playlistType": "MIX" } }
      ]
    }"#;

    const OWNED_PAGE_1: &str = r#"{
      "data": [
        { "id": "8c67ccd0-bd1c-4eae-91d0-c18afa9fa47c", "type": "playlists",
          "attributes": { "name": "Mine", "playlistType": "USER" } },
        { "id": "e4658ab2-ac28-41f8-a76b-6fd0b96e1168", "type": "playlists",
          "attributes": { "name": "Reya's Jams", "playlistType": "USER" } }
      ],
      "links": { "next": "/playlists?filter%5Bowners.id%5D=me&countryCode=US&page%5Bcursor%5D=owned-2" }
    }"#;

    const OWNED_PAGE_2: &str = r#"{
      "data": [
        { "id": "owned-third", "type": "playlists" }
      ]
    }"#;

    const PLAYLIST: &str = r#"{
      "data": {
        "id": "uuid-1", "type": "playlists",
        "attributes": {
          "name": "Road Trip", "description": "Windows down",
          "numberOfTrackItems": 3, "numberOfItems": 4, "playlistType": "USER"
        },
        "relationships": { "coverArt": { "data": [
          { "id": "art-1", "type": "artworks" }
        ] } }
      },
      "included": [
        { "id": "art-1", "type": "artworks", "attributes": {
          "mediaType": "IMAGE",
          "files": [{ "href": "https://resources.tidal.com/images/pl-1/320x320.jpg",
                      "meta": { "width": 320, "height": 320 } }] } }
      ]
    }"#;

    const PLAYLIST_TRACKS_PAGE_1: &str = r#"{
      "data": {
        "id": "uuid-2", "type": "playlists",
        "attributes": { "name": "Mix", "numberOfItems": 3, "description": "Evening mix" },
        "relationships": {
          "items": {
            "data": [
              { "id": "431291038", "type": "videos",
                "meta": { "itemId": "video-item", "addedAt": "2026-10-15T18:20:27.000000Z" } },
              { "id": "431291038", "type": "tracks",
                "meta": { "itemId": "item-1", "addedAt": "2026-10-15T18:20:28.091909Z" } },
              { "id": "431291038", "type": "tracks", "meta": { "itemId": "item-2" } },
              { "id": "999", "type": "tracks" }
            ],
            "links": { "next": "/playlists/uuid-2/relationships/items?page%5Bcursor%5D=next-1&countryCode=US" }
          },
          "coverArt": { "data": [ { "id": "art-2", "type": "artworks" } ] }
        }
      },
      "included": [
        { "id": "431291038", "type": "tracks",
          "attributes": {
            "title": "In the Name of the Father", "duration": "PT3M47S",
            "mediaTags": ["LOSSLESS"], "trackNumber": 1,
            "album": { "title": "The Book of Travis" }
          },
          "relationships": {
            "artists": { "data": [ { "id": "77", "type": "artists" } ] },
            "albums": { "data": [ { "id": "555", "type": "albums" } ] }
          } },
        { "id": "77", "type": "artists", "attributes": { "name": "Travis" } },
        { "id": "art-2", "type": "artworks", "attributes": {
          "mediaType": "IMAGE",
          "files": [{ "href": "https://resources.tidal.com/images/mix-2/320x320.jpg",
                      "meta": { "width": 320, "height": 320 } }] } }
      ]
    }"#;

    const PLAYLIST_TRACKS_PAGE_2: &str = r#"{
      "data": [
        { "id": "431291039", "type": "videos", "meta": { "itemId": "video-item-2" } },
        { "id": "431291039", "type": "tracks", "meta": { "itemId": "item-3" } }
      ],
      "included": [
        { "id": "431291039", "type": "tracks",
          "attributes": {
            "title": "Second Page", "duration": "PT2M",
            "mediaTags": ["HIRES_LOSSLESS"],
            "album": { "title": "The Book of Travis" }
          },
          "relationships": { "artists": { "data": [ { "id": "77", "type": "artists" } ] } } },
        { "id": "77", "type": "artists", "attributes": { "name": "Travis" } }
      ]
    }"#;

    #[tokio::test]
    async fn user_playlists_paginate_and_parse_types() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/v2/userCollectionPlaylists/me/relationships/items"))
            .and(query_param("countryCode", "US"))
            .and(query_param("include", "items.coverArt"))
            .and(query_param_is_missing("page[cursor]"))
            .respond_with(ResponseTemplate::new(200).set_body_json(fixture(USER_PLAYLISTS_PAGE_1)))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/v2/userCollectionPlaylists/me/relationships/items"))
            .and(query_param("countryCode", "US"))
            .and(query_param("include", "items.coverArt"))
            .and(query_param("page[cursor]", "pl-2"))
            .respond_with(ResponseTemplate::new(200).set_body_json(fixture(USER_PLAYLISTS_PAGE_2)))
            .expect(1)
            .mount(&server)
            .await;

        let (client, _rx) = test_client(&server);
        let playlists = client
            .get_user_playlists()
            .await
            .expect("user playlists should paginate");

        assert_eq!(
            playlists
                .iter()
                .map(|p| p.uuid.as_str())
                .collect::<Vec<_>>(),
            ["uuid-mine", "uuid-editorial", "uuid-mix"]
        );
        assert_eq!(playlists[0].title, "Road Trip");
        assert_eq!(
            playlists[0].number_of_tracks,
            Some(12),
            "numberOfTrackItems wins over numberOfItems (which counts videos)"
        );
        assert_eq!(playlists[0].description.as_deref(), Some("My jams"));
        assert_eq!(
            playlists[0].cover.as_deref(),
            Some("https://resources.tidal.com/images/pl/320x320.jpg")
        );
        assert_eq!(
            playlists[0].added_at.as_deref(),
            Some("2026-05-01T10:00:00.000Z")
        );
        assert_eq!(playlists[0].playlist_type.as_deref(), Some("USER"));

        assert_eq!(playlists[1].title, "Tidal Rising");
        assert_eq!(playlists[1].number_of_tracks, Some(30));
        assert_eq!(playlists[1].description, None);
        assert_eq!(playlists[1].playlist_type.as_deref(), Some("EDITORIAL"));
        assert_eq!(
            playlists[1].added_at.as_deref(),
            Some("2026-04-20T09:00:00.000Z")
        );

        assert_eq!(playlists[2].title, "My Mix 1");
        assert_eq!(playlists[2].number_of_tracks, Some(20));
        assert_eq!(playlists[2].playlist_type.as_deref(), Some("MIX"));
        assert_eq!(
            playlists[2].added_at.as_deref(),
            Some("2026-03-01T00:00:00.000Z")
        );

        let requests = requests_to(
            &server,
            "/v2/userCollectionPlaylists/me/relationships/items",
        )
        .await;
        assert_eq!(requests.len(), 2);
        assert_eq!(
            query_pairs(&requests[0]),
            vec![
                ("countryCode".to_owned(), "US".to_owned()),
                ("include".to_owned(), "items.coverArt".to_owned()),
            ]
        );
        assert_eq!(query_values(&requests[1], "page[cursor]"), ["pl-2"]);
        assert_eq!(
            query_values(&requests[1], "include"),
            ["items.coverArt"],
            "cursor pages re-send the coverArt include"
        );
    }

    #[tokio::test]
    async fn user_playlists_without_artwork_object_keep_cover_none() {
        let server = MockServer::start().await;
        const NO_ARTWORK: &str = r#"{
          "data": [
            { "id": "uuid-no-art", "type": "playlists", "meta": { "addedAt": "2026-05-01T10:00:00.000Z" } }
          ],
          "included": [
            { "id": "uuid-no-art", "type": "playlists",
              "attributes": { "name": "Coverless", "numberOfItems": 3, "playlistType": "USER" },
              "relationships": { "coverArt": { "data": [
                { "id": "art-not-included", "type": "artworks" }
              ] } } }
          ]
        }"#;
        Mock::given(method("GET"))
            .and(path("/v2/userCollectionPlaylists/me/relationships/items"))
            .and(query_param("include", "items.coverArt"))
            .respond_with(ResponseTemplate::new(200).set_body_json(fixture(NO_ARTWORK)))
            .expect(1)
            .mount(&server)
            .await;

        let (client, _rx) = test_client(&server);
        let playlists = client
            .get_user_playlists()
            .await
            .expect("user playlists should parse without artwork object");
        assert_eq!(playlists.len(), 1);
        assert_eq!(playlists[0].title, "Coverless");
        assert_eq!(
            playlists[0].cover, None,
            "a coverArt reference without its artwork object must not leak a raw artwork id"
        );
    }

    #[tokio::test]
    async fn owned_ids_parse() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/v2/playlists"))
            .and(query_param("countryCode", "US"))
            .and(query_param("filter[owners.id]", "me"))
            .and(query_param_is_missing("page[cursor]"))
            .respond_with(ResponseTemplate::new(200).set_body_json(fixture(OWNED_PAGE_1)))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/v2/playlists"))
            .and(query_param("countryCode", "US"))
            .and(query_param("filter[owners.id]", "me"))
            .and(query_param("page[cursor]", "owned-2"))
            .respond_with(ResponseTemplate::new(200).set_body_json(fixture(OWNED_PAGE_2)))
            .expect(1)
            .mount(&server)
            .await;

        let (client, _rx) = test_client(&server);
        let ids = client
            .get_owned_playlist_ids()
            .await
            .expect("owned playlist ids should paginate");

        let expected: HashSet<String> = [
            "8c67ccd0-bd1c-4eae-91d0-c18afa9fa47c",
            "e4658ab2-ac28-41f8-a76b-6fd0b96e1168",
            "owned-third",
        ]
        .into_iter()
        .map(str::to_owned)
        .collect();
        assert_eq!(ids, expected);

        let requests = requests_to(&server, "/v2/playlists").await;
        assert_eq!(requests.len(), 2);
        assert_eq!(
            query_pairs(&requests[0]),
            vec![
                ("countryCode".to_owned(), "US".to_owned()),
                ("filter[owners.id]".to_owned(), "me".to_owned()),
            ]
        );
        assert_eq!(query_values(&requests[1], "page[cursor]"), ["owned-2"]);
        assert_eq!(query_values(&requests[1], "filter[owners.id]"), ["me"]);
    }

    #[tokio::test]
    async fn playlist_and_tracks_parse_with_next_and_description() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/v2/playlists/uuid-1"))
            .and(query_param("countryCode", "US"))
            .and(query_param("include", "coverArt"))
            .respond_with(ResponseTemplate::new(200).set_body_json(fixture(PLAYLIST)))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/v2/playlists/uuid-2"))
            .and(query_param("countryCode", "US"))
            .and(query_param(
                "include",
                "items.artists,items.albums.coverArt,coverArt",
            ))
            .respond_with(ResponseTemplate::new(200).set_body_json(fixture(PLAYLIST_TRACKS_PAGE_1)))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/v2/playlists/uuid-2/relationships/items"))
            .and(query_param("countryCode", "US"))
            .and(query_param(
                "include",
                "items.artists,items.albums.coverArt",
            ))
            .and(query_param("page[cursor]", "next-1"))
            .respond_with(ResponseTemplate::new(200).set_body_json(fixture(PLAYLIST_TRACKS_PAGE_2)))
            .expect(1)
            .mount(&server)
            .await;

        let (client, _rx) = test_client(&server);

        let playlist = client
            .get_playlist("uuid-1")
            .await
            .expect("playlist should parse");
        assert_eq!(playlist.uuid, "uuid-1");
        assert_eq!(playlist.title, "Road Trip");
        assert_eq!(playlist.description.as_deref(), Some("Windows down"));
        assert_eq!(
            playlist.number_of_tracks,
            Some(3),
            "numberOfTrackItems wins over numberOfItems (which counts videos)"
        );
        assert_eq!(playlist.playlist_type.as_deref(), Some("USER"));
        assert_eq!(
            playlist.cover.as_deref(),
            Some("https://resources.tidal.com/images/pl-1/320x320.jpg")
        );

        let page = client
            .get_playlist_tracks("uuid-2", None)
            .await
            .expect("playlist tracks first page should parse");
        assert_eq!(page.total, 3);
        assert_eq!(
            page.next.as_deref(),
            Some("/playlists/uuid-2/relationships/items?page%5Bcursor%5D=next-1&countryCode=US")
        );
        assert_eq!(page.description.as_deref(), Some("Evening mix"));
        assert_eq!(
            page.cover.as_deref(),
            Some("https://resources.tidal.com/images/mix-2/320x320.jpg")
        );
        assert_eq!(page.tracks.len(), 2, "unresolved track id 999 is skipped");
        assert_eq!(
            page.tracks
                .iter()
                .map(|t| t.playlist_item_id.as_deref())
                .collect::<Vec<_>>(),
            [Some("item-1"), Some("item-2")]
        );
        assert_eq!(page.tracks[0].id, 431291038);
        assert_eq!(page.tracks[0].title, "In the Name of the Father");
        assert_eq!(page.tracks[0].duration, 227);
        assert_eq!(page.tracks[0].artist_names(), "Travis");
        assert_eq!(page.tracks[0].album_id(), Some(555));
        assert_eq!(page.tracks[0].album_title(), "The Book of Travis");
        assert_eq!(page.tracks[0].quality_badge(), Some("HI-FI"));
        assert_eq!(page.tracks[0].track_number, Some(1));
        assert_eq!(
            page.tracks[0].added_at.as_deref(),
            Some("2026-10-15T18:20:28.091909Z")
        );
        assert_eq!(page.tracks[1].playlist_item_id.as_deref(), Some("item-2"));
        assert_eq!(page.tracks[1].added_at, None);

        let next = page.next.as_deref().unwrap();
        let page2 = client
            .get_playlist_tracks("uuid-2", Some(next))
            .await
            .expect("playlist tracks next page should parse");
        assert_eq!(page2.tracks.len(), 1);
        assert_eq!(page2.tracks[0].id, 431291039);
        assert_eq!(page2.tracks[0].title, "Second Page");
        assert_eq!(page2.tracks[0].playlist_item_id.as_deref(), Some("item-3"));
        assert_eq!(page2.tracks[0].quality_badge(), Some("MAX"));
        assert_eq!(page2.total, 1);
        assert_eq!(page2.next, None);
        assert_eq!(page2.description, None);
        assert_eq!(page2.cover, None);

        let first = requests_to(&server, "/v2/playlists/uuid-2").await;
        assert_eq!(first.len(), 1);
        assert_eq!(
            query_pairs(&first[0]),
            vec![
                ("countryCode".to_owned(), "US".to_owned()),
                (
                    "include".to_owned(),
                    "items.artists,items.albums.coverArt,coverArt".to_owned()
                ),
            ]
        );

        let next_requests = requests_to(&server, "/v2/playlists/uuid-2/relationships/items").await;
        assert_eq!(next_requests.len(), 1);
        assert_eq!(
            query_pairs(&next_requests[0]),
            vec![
                ("page[cursor]".to_owned(), "next-1".to_owned()),
                ("countryCode".to_owned(), "US".to_owned()),
                (
                    "include".to_owned(),
                    "items.artists,items.albums.coverArt".to_owned()
                ),
            ],
            "next page keeps the link's query and appends the missing include"
        );

        let playlist_requests = requests_to(&server, "/v2/playlists/uuid-1").await;
        assert_eq!(playlist_requests.len(), 1);
        assert_eq!(
            query_pairs(&playlist_requests[0]),
            vec![
                ("countryCode".to_owned(), "US".to_owned()),
                ("include".to_owned(), "coverArt".to_owned()),
            ]
        );
    }

    #[test]
    fn playlist_track_counts_prefer_track_items_with_fallbacks() {
        let playlist = |value: serde_json::Value| {
            parse_playlist(
                &json!({
                    "data": {
                        "id": "uuid-x", "type": "playlists",
                        "attributes": value
                    }
                }),
                "uuid-x",
            )
        };
        assert_eq!(
            playlist(json!({"name": "P", "numberOfTrackItems": 12, "numberOfItems": 13}))
                .number_of_tracks,
            Some(12),
            "numberOfTrackItems is the track-only count"
        );
        assert_eq!(
            playlist(json!({"name": "P", "numberOfItems": 13})).number_of_tracks,
            Some(13),
            "numberOfItems remains the fallback"
        );
        assert_eq!(
            playlist(json!({"name": "P", "numberOfTracks": 7})).number_of_tracks,
            Some(7),
            "numberOfTracks remains the last fallback"
        );

        let (playlists, _) = parse_user_playlists_page(&json!({
            "data": [
                {"id": "p1", "type": "playlists"},
                {"id": "p2", "type": "playlists"},
                {"id": "p3", "type": "playlists"}
            ],
            "included": [
                {"id": "p1", "type": "playlists",
                 "attributes": {"name": "A", "numberOfTrackItems": 12, "numberOfItems": 13}},
                {"id": "p2", "type": "playlists",
                 "attributes": {"name": "B", "numberOfItems": 13}},
                {"id": "p3", "type": "playlists",
                 "attributes": {"name": "C", "numberOfTracks": 7}}
            ]
        }));
        assert_eq!(playlists[0].number_of_tracks, Some(12));
        assert_eq!(playlists[1].number_of_tracks, Some(13));
        assert_eq!(playlists[2].number_of_tracks, Some(7));
    }

    #[tokio::test]
    async fn owned_ids_pagination_loop_is_error_not_partial_success() {
        let server = MockServer::start().await;
        const LOOP_PAGE: &str = r#"{
          "data": [ { "id": "owned-a", "type": "playlists" } ],
          "links": { "meta": { "nextCursor": "same-cursor" } }
        }"#;
        Mock::given(method("GET"))
            .and(path("/v2/playlists"))
            .and(query_param_is_missing("page[cursor]"))
            .respond_with(ResponseTemplate::new(200).set_body_json(fixture(LOOP_PAGE)))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/v2/playlists"))
            .and(query_param("page[cursor]", "same-cursor"))
            .respond_with(ResponseTemplate::new(200).set_body_json(fixture(LOOP_PAGE)))
            .expect(1)
            .mount(&server)
            .await;

        let (client, _rx) = test_client(&server);
        let err = client
            .get_owned_playlist_ids()
            .await
            .expect_err("a repeated continuation must not certify a partial set");
        match err {
            ApiError::Api { status, message } => {
                assert_eq!(status, 508, "{message}");
                assert!(message.contains("pagination loop"), "{message}");
            }
            other => panic!("expected Api 508 pagination loop, got {other:?}"),
        }
        assert_eq!(requests_to(&server, "/v2/playlists").await.len(), 2);
    }

    #[tokio::test]
    async fn pagination_detects_cursor_and_link_forms_of_the_same_request() {
        let server = MockServer::start().await;
        const PAGE_1: &str = r#"{
          "data": [ { "id": "owned-a", "type": "playlists" } ],
          "links": { "meta": { "nextCursor": "c2" } }
        }"#;
        const PAGE_2: &str = r#"{
          "data": [ { "id": "owned-b", "type": "playlists" } ],
          "links": { "next": "/playlists?filter%5Bowners.id%5D=me&countryCode=US&page%5Bcursor%5D=c2" }
        }"#;
        Mock::given(method("GET"))
            .and(path("/v2/playlists"))
            .and(query_param_is_missing("page[cursor]"))
            .respond_with(ResponseTemplate::new(200).set_body_json(fixture(PAGE_1)))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/v2/playlists"))
            .and(query_param("page[cursor]", "c2"))
            .respond_with(ResponseTemplate::new(200).set_body_json(fixture(PAGE_2)))
            .expect(1)
            .mount(&server)
            .await;

        let (client, _rx) = test_client(&server);
        let err = client
            .get_owned_playlist_ids()
            .await
            .expect_err("link repeating the cursor request must be detected as a loop");
        match err {
            ApiError::Api { status, message } => {
                assert_eq!(status, 508, "{message}");
                assert!(message.contains("pagination loop"), "{message}");
            }
            other => panic!("expected Api 508 pagination loop, got {other:?}"),
        }
        assert_eq!(
            requests_to(&server, "/v2/playlists").await.len(),
            2,
            "the equivalent link request must be detected before it is fetched"
        );
    }

    #[tokio::test]
    async fn playlist_page_next_values_are_followed_unchanged() {
        let server = MockServer::start().await;
        const FIRST: &str = r#"{
          "data": {
            "id": "uuid-3", "type": "playlists",
            "attributes": { "numberOfItems": 2 },
            "relationships": {
              "items": {
                "data": [ { "id": "431291038", "type": "tracks", "meta": { "itemId": "r-1" } } ],
                "links": { "next": "playlists/uuid-3/relationships/items?page%5Bcursor%5D=rel-1&countryCode=US" }
              }
            }
          },
          "included": [
            { "id": "431291038", "type": "tracks", "attributes": { "title": "Relative Link Track", "duration": "PT1M" } }
          ]
        }"#;
        const NEXT: &str = r#"{
          "data": [ { "id": "431291039", "type": "tracks", "meta": { "itemId": "r-2" } } ],
          "included": [
            { "id": "431291039", "type": "tracks", "attributes": { "title": "Followed Next Link", "duration": "PT2M" } }
          ]
        }"#;
        const FIRST_CURSOR_ONLY: &str = r#"{
          "data": {
            "id": "uuid-4", "type": "playlists",
            "attributes": { "numberOfItems": 2 },
            "relationships": {
              "items": {
                "data": [ { "id": "431291040", "type": "tracks", "meta": { "itemId": "c-1" } } ],
                "links": { "meta": { "nextCursor": "cur/1+=" } }
              }
            }
          },
          "included": [
            { "id": "431291040", "type": "tracks", "attributes": { "title": "Cursor Only First Track", "duration": "PT1M" } }
          ]
        }"#;
        const CURSOR_ONLY_NEXT: &str = r#"{
          "data": [ { "id": "431291041", "type": "tracks", "meta": { "itemId": "c-2" } } ],
          "included": [
            { "id": "431291041", "type": "tracks", "attributes": { "title": "Cursor Only Second Track", "duration": "PT2M" } }
          ]
        }"#;
        Mock::given(method("GET"))
            .and(path("/v2/playlists/uuid-3"))
            .and(query_param("countryCode", "US"))
            .and(query_param(
                "include",
                "items.artists,items.albums.coverArt,coverArt",
            ))
            .respond_with(ResponseTemplate::new(200).set_body_json(fixture(FIRST)))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/v2/playlists/uuid-3/relationships/items"))
            .and(query_param("countryCode", "US"))
            .and(query_param(
                "include",
                "items.artists,items.albums.coverArt",
            ))
            .and(query_param("page[cursor]", "rel-1"))
            .respond_with(ResponseTemplate::new(200).set_body_json(fixture(NEXT)))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/v2/playlists/uuid-4"))
            .and(query_param("countryCode", "US"))
            .and(query_param(
                "include",
                "items.artists,items.albums.coverArt,coverArt",
            ))
            .respond_with(ResponseTemplate::new(200).set_body_json(fixture(FIRST_CURSOR_ONLY)))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/v2/playlists/uuid-4/relationships/items"))
            .and(query_param("countryCode", "US"))
            .and(query_param(
                "include",
                "items.artists,items.albums.coverArt",
            ))
            .and(query_param("page[cursor]", "cur/1+="))
            .respond_with(ResponseTemplate::new(200).set_body_json(fixture(CURSOR_ONLY_NEXT)))
            .expect(1)
            .mount(&server)
            .await;

        let (client, _rx) = test_client(&server);

        // (a1) Relative server links are normalized and followed unchanged.
        let first = client
            .get_playlist_tracks("uuid-3", None)
            .await
            .expect("first page");
        assert_eq!(
            first.next.as_deref(),
            Some("/playlists/uuid-3/relationships/items?page%5Bcursor%5D=rel-1&countryCode=US"),
            "server paths without a leading slash are normalized before being returned"
        );
        let second = client
            .get_playlist_tracks("uuid-3", first.next.as_deref())
            .await
            .expect("normalized link must be followed unchanged");
        assert_eq!(second.tracks.len(), 1);
        assert_eq!(second.tracks[0].title, "Followed Next Link");
        assert_eq!(second.tracks[0].playlist_item_id.as_deref(), Some("r-2"));

        // (a2) Cursor-only responses are wrapped as playlist relationship links
        // and that value is followed unchanged.
        let first_cursor = client
            .get_playlist_tracks("uuid-4", None)
            .await
            .expect("first cursor-only page");
        assert_eq!(
            first_cursor.next.as_deref(),
            Some("/playlists/uuid-4/relationships/items?page%5Bcursor%5D=cur%2F1%2B%3D"),
            "cursor-only next is returned as a playlist relationship link"
        );
        let second_cursor = client
            .get_playlist_tracks("uuid-4", first_cursor.next.as_deref())
            .await
            .expect("wrapped cursor link must be followed unchanged");
        assert_eq!(second_cursor.tracks.len(), 1);
        assert_eq!(second_cursor.tracks[0].title, "Cursor Only Second Track");
        assert_eq!(
            second_cursor.tracks[0].playlist_item_id.as_deref(),
            Some("c-2")
        );
        let cursor_requests =
            requests_to(&server, "/v2/playlists/uuid-4/relationships/items").await;
        assert_eq!(cursor_requests.len(), 1);
        assert_eq!(
            query_pairs(&cursor_requests[0]),
            vec![
                ("page[cursor]".to_owned(), "cur/1+=".to_owned()),
                (
                    "include".to_owned(),
                    "items.artists,items.albums.coverArt".to_owned()
                ),
                ("countryCode".to_owned(), "US".to_owned()),
            ]
        );
    }

    #[tokio::test]
    async fn playlist_page_foreign_next_link_is_rejected_without_sending_bearer() {
        let server = MockServer::start().await;
        let foreign = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"data": []})))
            .mount(&foreign)
            .await;

        let (client, _rx) = test_client(&server);
        let foreign_next = format!(
            "{}/v2/playlists/uuid-3/relationships/items?page%5Bcursor%5D=c1",
            foreign.uri()
        );
        let err = client
            .get_playlist_tracks("uuid-3", Some(&foreign_next))
            .await
            .expect_err("foreign-origin next link must be rejected");
        assert!(
            matches!(&err, ApiError::Api { status: 400, message } if message.contains("origin")),
            "unexpected error: {err:?}"
        );
        assert!(
            foreign
                .received_requests()
                .await
                .unwrap_or_default()
                .is_empty(),
            "foreign origin must never receive the bearer token"
        );
        assert!(
            recorded(&server).await.is_empty(),
            "rejected next link must not trigger auth or API requests"
        );
    }

    #[tokio::test]
    async fn malformed_continuation_link_is_api_400_while_invalid_base_stays_transport() {
        let server = MockServer::start().await;
        let (client, _rx) = test_client(&server);

        let err = client
            .get_playlist_tracks("uuid-3", Some("https://[::1"))
            .await
            .expect_err("malformed continuation URL must be rejected");
        assert!(
            matches!(&err, ApiError::Api { status: 400, .. }),
            "malformed continuation must be a page-level 4xx, not Transport: {err:?}"
        );
        assert!(recorded(&server).await.is_empty());
    }

    #[tokio::test]
    async fn playlist_tracks_next_is_always_a_continuation_link() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/v2/legacy-cursor"))
            .and(query_param("countryCode", "US"))
            .and(query_param(
                "include",
                "items.artists,items.albums.coverArt",
            ))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"data": []})))
            .expect(1)
            .mount(&server)
            .await;

        let (client, _rx) = test_client(&server);
        let page = client
            .get_playlist_tracks("uuid-3", Some("legacy-cursor"))
            .await
            .expect("next is handled as a continuation link only");
        assert!(page.tracks.is_empty());
        assert!(page.next.is_none());
        let link_requests = requests_to(&server, "/v2/legacy-cursor").await;
        assert_eq!(link_requests.len(), 1);
        assert!(
            query_values(&link_requests[0], "page[cursor]").is_empty(),
            "next must never be reinterpreted as a raw page[cursor]"
        );
        assert!(
            requests_to(&server, "/v2/playlists/uuid-3/relationships/items")
                .await
                .is_empty(),
            "no cursor request is sent for the playlist relationship path"
        );
    }

    #[tokio::test]
    async fn playlist_create_rename_delete_request_shapes() {
        let server = MockServer::start().await;

        let created_body = json!({
            "data": {
                "type": "playlists",
                "attributes": { "name": "Road Trip", "description": "", "accessType": "UNLISTED" }
            }
        });
        Mock::given(method("POST"))
            .and(path("/v2/playlists"))
            .and(bearer_token("test-token"))
            .and(query_param("countryCode", "US"))
            .and(body_json(created_body.clone()))
            .respond_with(ResponseTemplate::new(201).set_body_json(json!({
                "data": {
                    "id": "pl-new",
                    "type": "playlists",
                    "attributes": {
                        "name": "Road Trip",
                        "description": "",
                        "createdAt": "2026-10-15T18:20:19.824299Z",
                        "accessType": "UNLISTED",
                        "playlistType": "USER"
                    }
                }
            })))
            .expect(1)
            .mount(&server)
            .await;

        let rename_body = json!({
            "data": {
                "id": "pl-new",
                "type": "playlists",
                "attributes": { "name": "New Name" }
            }
        });
        Mock::given(method("PATCH"))
            .and(path("/v2/playlists/pl-new"))
            .and(bearer_token("test-token"))
            .and(query_param("countryCode", "US"))
            .and(body_json(rename_body.clone()))
            .respond_with(ResponseTemplate::new(200))
            .expect(1)
            .mount(&server)
            .await;

        Mock::given(method("DELETE"))
            .and(path("/v2/playlists/pl-new"))
            .and(bearer_token("test-token"))
            .and(query_param("countryCode", "US"))
            .respond_with(ResponseTemplate::new(204))
            .expect(1)
            .mount(&server)
            .await;

        let (client, _rx) = test_client(&server);
        let playlist = client
            .create_playlist("Road Trip")
            .await
            .expect("create playlist should parse");
        assert_eq!(playlist.uuid, "pl-new");
        assert_eq!(playlist.title, "Road Trip");
        assert_eq!(playlist.number_of_tracks, Some(0));
        assert_eq!(playlist.description.as_deref(), Some(""));
        assert_eq!(playlist.cover, None);
        assert_eq!(
            playlist.added_at.as_deref(),
            Some("2026-10-15T18:20:19.824299Z")
        );
        assert_eq!(playlist.playlist_type.as_deref(), Some("USER"));

        client
            .rename_playlist("pl-new", "New Name")
            .await
            .expect("rename playlist");
        client
            .delete_playlist("pl-new")
            .await
            .expect("delete playlist");

        let posts = requests_to(&server, "/v2/playlists").await;
        assert_eq!(posts.len(), 1);
        assert_eq!(posts[0].method.as_str(), "POST");
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&posts[0].body).unwrap(),
            created_body
        );

        let patches = requests_to(&server, "/v2/playlists/pl-new")
            .await
            .into_iter()
            .filter(|request| request.method.as_str() == "PATCH")
            .collect::<Vec<_>>();
        assert_eq!(patches.len(), 1);
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&patches[0].body).unwrap(),
            rename_body
        );

        let deletes = requests_to(&server, "/v2/playlists/pl-new")
            .await
            .into_iter()
            .filter(|request| request.method.as_str() == "DELETE")
            .collect::<Vec<_>>();
        assert_eq!(deletes.len(), 1);
        assert!(
            deletes[0].body.is_empty(),
            "delete playlist is sent with no body"
        );
    }

    #[tokio::test]
    async fn add_to_playlist_returns_added_and_skipped() {
        let server = MockServer::start().await;

        let added_body = json!({"data": [{"id": "431291038", "type": "tracks"}]});
        Mock::given(method("POST"))
            .and(path("/v2/playlists/uuid-added/relationships/items"))
            .and(bearer_token("test-token"))
            .and(query_param("countryCode", "US"))
            .and(body_json(added_body.clone()))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "data": [{
                    "id": "431291038",
                    "type": "tracks",
                    "meta": {
                        "itemId": "item-added",
                        "addedAt": "2026-10-15T18:20:28.091909Z"
                    }
                }],
                "meta": { "skipped": [] }
            })))
            .expect(1)
            .mount(&server)
            .await;

        let skipped_body = json!({"data": [{"id": "189681882", "type": "tracks"}]});
        Mock::given(method("POST"))
            .and(path("/v2/playlists/uuid-skipped/relationships/items"))
            .and(bearer_token("test-token"))
            .and(query_param("countryCode", "US"))
            .and(body_json(skipped_body.clone()))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "data": [{
                    "id": "189681882",
                    "type": "tracks",
                    "meta": { "itemId": "item-ignored" }
                }],
                "meta": {
                    "skipped": [{
                        "id": "189681882",
                        "type": "tracks",
                        "reason": "NOT_FOUND"
                    }]
                }
            })))
            .expect(1)
            .mount(&server)
            .await;

        let (client, _rx) = test_client(&server);
        assert_eq!(
            client
                .add_to_playlist("uuid-added", 431291038)
                .await
                .expect("add should return Added"),
            AddOutcome::Added {
                item_id: "item-added".to_owned()
            }
        );
        assert_eq!(
            client
                .add_to_playlist("uuid-skipped", 189681882)
                .await
                .expect("add should return Skipped"),
            AddOutcome::Skipped {
                reason: "NOT_FOUND".to_owned()
            }
        );

        let requests = recorded(&server).await;
        assert_eq!(requests.len(), 2);
        for request in &requests {
            assert_eq!(request.method.as_str(), "POST");
            assert_eq!(
                query_pairs(request),
                vec![("countryCode".to_owned(), "US".to_owned())]
            );
        }
    }

    #[tokio::test]
    async fn remove_and_move_playlist_item_include_item_ids() {
        let server = MockServer::start().await;

        let remove_body = json!({
            "data": [{
                "id": "555",
                "type": "tracks",
                "meta": { "itemId": "item-r" }
            }]
        });
        Mock::given(method("DELETE"))
            .and(path("/v2/playlists/uuid-r/relationships/items"))
            .and(bearer_token("test-token"))
            .and(query_param("countryCode", "US"))
            .and(body_json(remove_body.clone()))
            .respond_with(ResponseTemplate::new(204))
            .expect(1)
            .mount(&server)
            .await;

        let move_body = json!({
            "data": [{
                "id": "666",
                "type": "tracks",
                "meta": { "itemId": "item-m" }
            }],
            "meta": { "positionBefore": "item-before" }
        });
        Mock::given(method("PATCH"))
            .and(path("/v2/playlists/uuid-m/relationships/items"))
            .and(bearer_token("test-token"))
            .and(query_param("countryCode", "US"))
            .and(body_json(move_body.clone()))
            .respond_with(ResponseTemplate::new(200))
            .expect(1)
            .mount(&server)
            .await;

        let move_end_body = json!({
            "data": [{
                "id": "777",
                "type": "tracks",
                "meta": { "itemId": "item-end" }
            }]
        });
        Mock::given(method("PATCH"))
            .and(path("/v2/playlists/uuid-m2/relationships/items"))
            .and(bearer_token("test-token"))
            .and(query_param("countryCode", "US"))
            .and(body_json(move_end_body.clone()))
            .respond_with(ResponseTemplate::new(200))
            .expect(1)
            .mount(&server)
            .await;

        let (client, _rx) = test_client(&server);
        client
            .remove_from_playlist("uuid-r", 555, "item-r")
            .await
            .expect("remove should send item id");
        client
            .move_in_playlist("uuid-m", 666, "item-m", Some("item-before"))
            .await
            .expect("move before item");
        client
            .move_in_playlist("uuid-m2", 777, "item-end", None)
            .await
            .expect("move to end");

        let removes = requests_to(&server, "/v2/playlists/uuid-r/relationships/items").await;
        assert_eq!(removes.len(), 1);
        assert_eq!(removes[0].method.as_str(), "DELETE");
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&removes[0].body).unwrap(),
            remove_body
        );

        let moves = requests_to(&server, "/v2/playlists/uuid-m/relationships/items").await;
        assert_eq!(moves.len(), 1);
        assert_eq!(moves[0].method.as_str(), "PATCH");
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&moves[0].body).unwrap(),
            move_body
        );

        let end_moves = requests_to(&server, "/v2/playlists/uuid-m2/relationships/items").await;
        assert_eq!(end_moves.len(), 1);
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&end_moves[0].body).unwrap(),
            move_end_body,
            "moving to the end omits the top-level meta"
        );
    }

    #[tokio::test]
    async fn save_and_unsave_playlist_request_shapes() {
        let server = MockServer::start().await;
        let body = json!({"data": [{"id": "uuid-save", "type": "playlists"}]});

        Mock::given(method("POST"))
            .and(path("/v2/userCollectionPlaylists/me/relationships/items"))
            .and(bearer_token("test-token"))
            .and(query_param("countryCode", "US"))
            .and(body_json(body.clone()))
            .respond_with(ResponseTemplate::new(204))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("DELETE"))
            .and(path("/v2/userCollectionPlaylists/me/relationships/items"))
            .and(bearer_token("test-token"))
            .and(query_param("countryCode", "US"))
            .and(body_json(body.clone()))
            .respond_with(ResponseTemplate::new(204))
            .expect(1)
            .mount(&server)
            .await;

        let (client, _rx) = test_client(&server);
        client
            .set_playlist_saved("uuid-save", true)
            .await
            .expect("save playlist POST");
        client
            .set_playlist_saved("uuid-save", false)
            .await
            .expect("save playlist DELETE");

        let requests = recorded(&server).await;
        assert_eq!(requests.len(), 2);
        assert_eq!(requests[0].method.as_str(), "POST");
        assert_eq!(requests[1].method.as_str(), "DELETE");
        for request in &requests {
            assert_eq!(
                request.url.path(),
                "/v2/userCollectionPlaylists/me/relationships/items"
            );
            let sent: serde_json::Value = serde_json::from_slice(&request.body).unwrap();
            assert_eq!(sent, body);
        }
    }

    #[tokio::test]
    async fn create_playlist_without_uuid_reports_unconfirmed_create() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v2/playlists"))
            .and(bearer_token("test-token"))
            .and(query_param("countryCode", "US"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "data": {
                    "type": "playlists",
                    "attributes": { "name": "Road Trip" }
                }
            })))
            .expect(1)
            .mount(&server)
            .await;

        let (client, _rx) = test_client(&server);
        let err = client
            .create_playlist("Road Trip")
            .await
            .expect_err("a 2xx without a playlist UUID must not look like success");

        match err {
            ApiError::Api { status, message } => {
                assert_eq!(status, 200);
                assert!(
                    message.contains("may have created the playlist"),
                    "{message}"
                );
                assert!(message.contains("no UUID"), "{message}");
                assert!(
                    message.contains("refresh playlists before retrying"),
                    "{message}"
                );
            }
            other => panic!("expected Api unconfirmed-create error, got {other:?}"),
        }
        assert_eq!(
            requests_to(&server, "/v2/playlists").await.len(),
            1,
            "an unconfirmed create must not be retried automatically"
        );
    }

    #[tokio::test]
    async fn create_playlist_transport_failure_marks_outcome_unknown() {
        // A local listener that accepts the TCP connection, reads the request
        // and closes without answering: the connect phase succeeded, so this
        // exercises the post-send "maybe the playlist exists" path.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind local listener");
        let address = listener.local_addr().expect("local address");
        let server_task = tokio::spawn(async move {
            use tokio::io::AsyncReadExt as _;
            if let Ok((mut stream, _)) = listener.accept().await {
                let mut buf = [0u8; 2048];
                let _ = stream.read(&mut buf).await;
                drop(stream);
            }
        });

        let base = format!("http://{address}");
        let endpoints = Endpoints {
            auth: format!("{base}/oauth2"),
            v1: format!("{base}/v1"),
            v2: format!("{base}/v2"),
        };
        let (tx, _rx) = unbounded_channel();
        let client = ApiClient::new(&test_config(), endpoints, tx);

        let err = client
            .create_playlist("Road Trip")
            .await
            .expect_err("a closed connection without a response is not success");
        match err {
            ApiError::Transport(message) => {
                assert!(
                    message.contains("create_playlist: outcome unknown"),
                    "{message}"
                );
                assert!(
                    message.contains("refresh playlists before retrying"),
                    "{message}"
                );
            }
            other => panic!("expected Transport outcome-unknown error, got {other:?}"),
        }
        server_task.await.expect("listener task");

        // Connect-phase failures stay plain Transport: the request never
        // reached Tidal, so the caller knows no playlist was created.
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
        let err = client
            .create_playlist("Road Trip")
            .await
            .expect_err("connection refused must be an error");
        match err {
            ApiError::Transport(message) => {
                assert!(!message.contains("outcome unknown"), "{message}");
                assert!(!message.contains("refresh playlists"), "{message}");
            }
            other => panic!("expected plain Transport connect error, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn create_playlist_server_errors_mark_outcome_unknown_while_4xx_is_rejection() {
        for (status, unknown) in [
            (500u16, true),
            (503, true),
            (429, true),
            (400, false),
            (403, false),
            (409, false),
        ] {
            let server = MockServer::start().await;
            let detail = format!("detail-{status}");
            Mock::given(method("POST"))
                .and(path("/v2/playlists"))
                .and(bearer_token("test-token"))
                .and(query_param("countryCode", "US"))
                .respond_with(ResponseTemplate::new(status).set_body_json(json!({
                    "errors": [{ "detail": detail.clone() }]
                })))
                .expect(1)
                .mount(&server)
                .await;

            let (client, _rx) = test_client(&server);
            let err = client
                .create_playlist("Road Trip")
                .await
                .expect_err("an error HTTP status must fail");

            match err {
                ApiError::Api {
                    status: got,
                    message,
                } => {
                    assert_eq!(got, status);
                    if unknown {
                        assert!(message.contains("outcome unknown"), "{status}: {message}");
                        assert!(
                            message.contains("refresh playlists before retrying"),
                            "{status}: {message}"
                        );
                    } else {
                        assert!(message.contains(&detail), "{status}: {message}");
                        assert!(!message.contains("outcome unknown"), "{status}: {message}");
                        assert!(
                            !message.contains("refresh playlists"),
                            "{status}: {message}"
                        );
                    }
                }
                other => panic!("status {status}: expected Api error, got {other:?}"),
            }
        }
    }

    #[tokio::test]
    async fn create_playlist_redirect_hop_failure_is_outcome_unknown() {
        let closed = std::net::TcpListener::bind("127.0.0.1:0").expect("bind ephemeral port");
        let closed_address = closed.local_addr().expect("local address");
        drop(closed);
        let redirect_target = format!("http://{closed_address}/redirected-create");

        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v2/playlists"))
            .and(bearer_token("test-token"))
            .and(query_param("countryCode", "US"))
            .respond_with(ResponseTemplate::new(307).insert_header("Location", redirect_target))
            .expect(1)
            .mount(&server)
            .await;

        let (client, _rx) = test_client(&server);
        let err = client
            .create_playlist("Road Trip")
            .await
            .expect_err("a redirect hop followed by a failed connect is not a definite non-create");

        match err {
            ApiError::Transport(message) => {
                assert!(
                    message.contains("create_playlist: outcome unknown"),
                    "{message}"
                );
                assert!(
                    message.contains("refresh playlists before retrying"),
                    "{message}"
                );
                assert!(message.contains("307"), "status missing: {message}");
                assert!(message.contains("not replayed"), "{message}");
                assert!(!message.contains("127.0.0.1"), "URL leaked: {message}");
                assert!(
                    !message.contains("/redirected-create"),
                    "redirect URL leaked: {message}"
                );
            }
            other => panic!("expected Transport outcome-unknown error, got {other:?}"),
        }
        assert_eq!(requests_to(&server, "/v2/playlists").await.len(), 1);
    }

    #[tokio::test]
    async fn create_playlist_truncated_500_body_preserves_unknown_outcome() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind local listener");
        let address = listener.local_addr().expect("local address");
        let server_task = tokio::spawn(async move {
            use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
            let (mut stream, _) = listener.accept().await.expect("accept client");
            let mut buf = [0u8; 2048];
            let _ = stream.read(&mut buf).await;
            let body = "{\"errors\":[{\"detail\":\"Internal";
            let response = format!(
                "HTTP/1.1 500 Internal Server Error\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len() + 50
            );
            let _ = stream.write_all(response.as_bytes()).await;
            let _ = stream.shutdown().await;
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

        let err = client
            .create_playlist("Road Trip")
            .await
            .expect_err("a truncated 500 must not look like success");
        match err {
            ApiError::Api { status, message } => {
                assert_eq!(status, 500);
                assert!(message.contains("outcome unknown"), "{message}");
                assert!(
                    message.contains("refresh playlists before retrying"),
                    "{message}"
                );
            }
            other => panic!("expected Api 500 outcome-unknown, got {other:?}"),
        }
        tokio::time::timeout(std::time::Duration::from_secs(5), server_task)
            .await
            .expect("raw server timed out")
            .expect("raw server task");
    }

    #[tokio::test]
    async fn add_to_playlist_missing_item_id_reports_unconfirmed_add() {
        let server = MockServer::start().await;
        let add_body = json!({"data": [{"id": "431291038", "type": "tracks"}]});
        Mock::given(method("POST"))
            .and(path("/v2/playlists/uuid-add/relationships/items"))
            .and(bearer_token("test-token"))
            .and(query_param("countryCode", "US"))
            .and(body_json(add_body))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "data": [{ "id": "431291038", "type": "tracks", "meta": {} }],
                "meta": { "skipped": [] }
            })))
            .expect(1)
            .mount(&server)
            .await;

        let (client, _rx) = test_client(&server);
        let err = client
            .add_to_playlist("uuid-add", 431291038)
            .await
            .expect_err("a 2xx with neither itemId nor skipped must not look like success");

        match err {
            ApiError::Api { status, message } => {
                assert_eq!(status, 200);
                assert!(message.contains("may have added the track"), "{message}");
                assert!(message.contains("no item id"), "{message}");
                assert!(
                    message.contains("refresh the playlist's items before retrying"),
                    "{message}"
                );
            }
            other => panic!("expected Api unconfirmed-add error, got {other:?}"),
        }
        assert_eq!(
            requests_to(&server, "/v2/playlists/uuid-add/relationships/items")
                .await
                .len(),
            1,
            "an unconfirmed add must not be retried automatically"
        );
    }

    #[tokio::test]
    async fn add_to_playlist_transport_failure_marks_outcome_unknown() {
        // Accepts, reads the request and closes without answering: the request
        // may have reached Tidal, so the outcome is unknown.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind local listener");
        let address = listener.local_addr().expect("local address");
        let server_task = tokio::spawn(async move {
            use tokio::io::AsyncReadExt as _;
            if let Ok((mut stream, _)) = listener.accept().await {
                let mut buf = [0u8; 2048];
                let _ = stream.read(&mut buf).await;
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

        let err = client
            .add_to_playlist("uuid-add", 431291038)
            .await
            .expect_err("a closed connection without a response is not success");
        match err {
            ApiError::Transport(message) => {
                assert!(
                    message.contains("add_to_playlist: outcome unknown"),
                    "{message}"
                );
                assert!(
                    message.contains("refresh the playlist's items before retrying"),
                    "{message}"
                );
                assert!(!message.contains("127.0.0.1"), "URL leaked: {message}");
            }
            other => panic!("expected Transport outcome-unknown error, got {other:?}"),
        }
        server_task.await.expect("listener task");

        // A direct connect refusal with no redirect hop stays plain Transport.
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
        let err = client
            .add_to_playlist("uuid-add", 431291038)
            .await
            .expect_err("connection refused must be an error");
        match err {
            ApiError::Transport(message) => {
                assert!(!message.contains("outcome unknown"), "{message}");
                assert!(
                    !message.contains("refresh the playlist's items"),
                    "{message}"
                );
            }
            other => panic!("expected plain Transport connect error, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn add_to_playlist_truncated_success_body_marks_outcome_unknown() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind local listener");
        let address = listener.local_addr().expect("local address");
        let server_task = tokio::spawn(async move {
            use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
            let (mut stream, _) = listener.accept().await.expect("accept client");
            let mut buf = [0u8; 2048];
            let _ = stream.read(&mut buf).await;
            let body = "{\"data\":[{\"id\":\"431291038\",\"type\":\"tracks\",\"meta\":{\"itemId\":\"item-1\"";
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len() + 50
            );
            let _ = stream.write_all(response.as_bytes()).await;
            let _ = stream.shutdown().await;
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

        let err = client
            .add_to_playlist("uuid-add", 431291038)
            .await
            .expect_err("a truncated 2xx body must not look like success");
        match err {
            ApiError::Transport(message) => {
                assert!(
                    message.contains("add_to_playlist: outcome unknown"),
                    "{message}"
                );
                assert!(
                    message.contains("refresh the playlist's items before retrying"),
                    "{message}"
                );
                assert!(!message.contains("127.0.0.1"), "URL leaked: {message}");
            }
            other => panic!("expected Transport outcome-unknown error, got {other:?}"),
        }
        tokio::time::timeout(std::time::Duration::from_secs(5), server_task)
            .await
            .expect("raw server timed out")
            .expect("raw server task");
    }

    #[tokio::test]
    async fn add_to_playlist_redirect_307_is_outcome_unknown_not_replayed() {
        let server = MockServer::start().await;
        let redirect_target = format!("{}/redirected-add", server.uri());
        Mock::given(method("POST"))
            .and(path("/v2/playlists/uuid-add/relationships/items"))
            .and(bearer_token("test-token"))
            .and(query_param("countryCode", "US"))
            .respond_with(ResponseTemplate::new(307).insert_header("Location", redirect_target))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/redirected-add"))
            .respond_with(
                ResponseTemplate::new(401)
                    .set_body_json(json!({"errors": [{"detail": "Unauthorized"}]})),
            )
            .mount(&server)
            .await;

        let (client, _rx) = test_client(&server);
        let err = client
            .add_to_playlist("uuid-add", 431291038)
            .await
            .expect_err("a 307 redirect must be surfaced, not replayed");

        match err {
            ApiError::Transport(message) => {
                assert!(
                    message.contains("add_to_playlist: outcome unknown"),
                    "{message}"
                );
                assert!(
                    message.contains("refresh the playlist's items before retrying"),
                    "{message}"
                );
                assert!(message.contains("307"), "status missing: {message}");
                assert!(message.contains("not replayed"), "{message}");
                assert!(message.contains("redirect"), "{message}");
            }
            other => panic!("expected Transport outcome-unknown error, got {other:?}"),
        }
        assert_eq!(
            requests_to(&server, "/v2/playlists/uuid-add/relationships/items")
                .await
                .len(),
            1,
            "only the original add POST is attempted"
        );
        assert!(
            requests_to(&server, "/redirected-add").await.is_empty(),
            "the redirect target must receive zero requests"
        );
        assert!(
            requests_to(&server, "/oauth2/token").await.is_empty(),
            "a redirect must not trigger a token refresh"
        );
    }

    #[tokio::test]
    async fn create_playlist_redirect_307_is_outcome_unknown_not_replayed() {
        let server = MockServer::start().await;
        let redirect_target = format!("{}/redirected-playlists", server.uri());
        Mock::given(method("POST"))
            .and(path("/v2/playlists"))
            .and(bearer_token("test-token"))
            .and(query_param("countryCode", "US"))
            .respond_with(ResponseTemplate::new(307).insert_header("Location", redirect_target))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/redirected-playlists"))
            .respond_with(
                ResponseTemplate::new(401)
                    .set_body_json(json!({"errors": [{"detail": "Unauthorized"}]})),
            )
            .mount(&server)
            .await;

        let (client, _rx) = test_client(&server);
        let err = client
            .create_playlist("Road Trip")
            .await
            .expect_err("a 307 redirect must be surfaced, not replayed");

        match err {
            ApiError::Transport(message) => {
                assert!(
                    message.contains("create_playlist: outcome unknown"),
                    "{message}"
                );
                assert!(
                    message.contains("refresh playlists before retrying"),
                    "{message}"
                );
                assert!(message.contains("307"), "status missing: {message}");
                assert!(message.contains("not replayed"), "{message}");
                assert!(message.contains("redirect"), "{message}");
            }
            other => panic!("expected Transport outcome-unknown error, got {other:?}"),
        }
        assert_eq!(
            requests_to(&server, "/v2/playlists").await.len(),
            1,
            "only the original create POST is attempted"
        );
        assert!(
            requests_to(&server, "/redirected-playlists")
                .await
                .is_empty(),
            "the redirect target must receive zero requests"
        );
        assert!(
            requests_to(&server, "/oauth2/token").await.is_empty(),
            "a redirect must not trigger a token refresh"
        );
    }

    #[tokio::test]
    async fn create_playlist_direct_401_refreshes_once_and_retries() {
        let server = MockServer::start().await;
        let create_body = json!({
            "data": {
                "type": "playlists",
                "attributes": { "name": "Road Trip", "description": "", "accessType": "UNLISTED" }
            }
        });
        Mock::given(method("POST"))
            .and(path("/v2/playlists"))
            .and(bearer_token("test-token"))
            .and(query_param("countryCode", "US"))
            .and(body_json(create_body.clone()))
            .respond_with(
                ResponseTemplate::new(401)
                    .set_body_json(json!({"errors": [{"detail": "Token expired"}]})),
            )
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/oauth2/token"))
            .and(basic_auth("cid", "csecret"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "access_token": "fresh-access",
                "refresh_token": "refresh-2",
                "expires_in": 3600
            })))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/v1/sessions"))
            .and(bearer_token("fresh-access"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "sessionId": "sess-new",
                "userId": 7,
                "countryCode": "UY"
            })))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/v2/playlists"))
            .and(bearer_token("fresh-access"))
            .and(query_param("countryCode", "UY"))
            .and(body_json(create_body))
            .respond_with(ResponseTemplate::new(201).set_body_json(json!({
                "data": {
                    "id": "pl-retry",
                    "type": "playlists",
                    "attributes": { "name": "Road Trip", "createdAt": "2026-10-15T18:20:19Z" }
                }
            })))
            .expect(1)
            .mount(&server)
            .await;

        let (client, mut rx) = test_client(&server);
        let playlist = client
            .create_playlist("Road Trip")
            .await
            .expect("a direct 401 should refresh once and retry");
        assert_eq!(playlist.uuid, "pl-retry");

        assert_eq!(requests_to(&server, "/oauth2/token").await.len(), 1);
        assert_eq!(requests_to(&server, "/v2/playlists").await.len(), 2);
        let update = rx.try_recv().expect("refresh emits token update");
        assert_eq!(update.access_token, "fresh-access");
    }

    #[tokio::test]
    async fn add_to_playlist_direct_401_refreshes_once_and_retries() {
        let server = MockServer::start().await;
        let add_body = json!({"data": [{"id": "431291038", "type": "tracks"}]});
        Mock::given(method("POST"))
            .and(path("/v2/playlists/uuid-add/relationships/items"))
            .and(bearer_token("test-token"))
            .and(query_param("countryCode", "US"))
            .and(body_json(add_body.clone()))
            .respond_with(
                ResponseTemplate::new(401)
                    .set_body_json(json!({"errors": [{"detail": "Token expired"}]})),
            )
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/oauth2/token"))
            .and(basic_auth("cid", "csecret"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "access_token": "fresh-access",
                "refresh_token": "refresh-2",
                "expires_in": 3600
            })))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/v1/sessions"))
            .and(bearer_token("fresh-access"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "sessionId": "sess-new",
                "userId": 7,
                "countryCode": "UY"
            })))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/v2/playlists/uuid-add/relationships/items"))
            .and(bearer_token("fresh-access"))
            .and(query_param("countryCode", "UY"))
            .and(body_json(add_body))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "data": [{
                    "id": "431291038",
                    "type": "tracks",
                    "meta": { "itemId": "item-retry" }
                }],
                "meta": { "skipped": [] }
            })))
            .expect(1)
            .mount(&server)
            .await;

        let (client, mut rx) = test_client(&server);
        let outcome = client
            .add_to_playlist("uuid-add", 431291038)
            .await
            .expect("a direct 401 should refresh once and retry");
        assert_eq!(
            outcome,
            AddOutcome::Added {
                item_id: "item-retry".to_owned()
            }
        );
        assert_eq!(requests_to(&server, "/oauth2/token").await.len(), 1);
        assert_eq!(
            requests_to(&server, "/v2/playlists/uuid-add/relationships/items")
                .await
                .len(),
            2
        );
        let update = rx.try_recv().expect("refresh emits token update");
        assert_eq!(update.access_token, "fresh-access");
    }

    #[test]
    fn parse_add_outcome_requires_usable_item_id_or_skipped_object() {
        // Blank itemId with empty skipped is not a usable Added outcome.
        assert!(
            parse_add_outcome(&json!({
                "data": [{ "id": "431291038", "type": "tracks", "meta": { "itemId": " " } }],
                "meta": { "skipped": [] }
            }))
            .is_err()
        );
        assert!(
            parse_add_outcome(&json!({
                "data": [{ "id": "431291038", "type": "tracks", "meta": { "itemId": "" } }],
                "meta": { "skipped": [] }
            }))
            .is_err()
        );
        // Null or non-object skipped entries do not confirm a skip.
        assert!(parse_add_outcome(&json!({"data": [], "meta": { "skipped": [null] }})).is_err());
        assert!(parse_add_outcome(&json!({"data": [], "meta": { "skipped": ["text"] }})).is_err());
        // A valid skipped object with a missing/non-string reason falls back to UNKNOWN.
        assert_eq!(
            parse_add_outcome(&json!({
                "data": [],
                "meta": { "skipped": [{ "id": "1", "type": "tracks" }] }
            }))
            .unwrap(),
            AddOutcome::Skipped {
                reason: "UNKNOWN".to_owned()
            }
        );
        assert_eq!(
            parse_add_outcome(&json!({
                "data": [],
                "meta": { "skipped": [{ "reason": "NOT_FOUND" }] }
            }))
            .unwrap(),
            AddOutcome::Skipped {
                reason: "NOT_FOUND".to_owned()
            }
        );
        // Nonblank itemIds keep the server's exact string (spaces included).
        assert_eq!(
            parse_add_outcome(&json!({
                "data": [{ "id": "431291038", "type": "tracks", "meta": { "itemId": " item-7 " } }],
                "meta": { "skipped": [null] }
            }))
            .unwrap(),
            AddOutcome::Added {
                item_id: " item-7 ".to_owned()
            }
        );
        assert_eq!(
            parse_add_outcome(&json!({
                "data": [{ "id": "431291038", "type": "tracks", "meta": { "itemId": "item-9 " } }],
                "meta": { "skipped": [] }
            }))
            .unwrap(),
            AddOutcome::Added {
                item_id: "item-9 ".to_owned()
            }
        );
    }

    #[tokio::test]
    async fn add_to_playlist_blank_item_id_or_null_skipped_is_unconfirmed_add() {
        let scenarios = [
            json!({
                "data": [{ "id": "431291038", "type": "tracks", "meta": { "itemId": " " } }],
                "meta": { "skipped": [] }
            }),
            json!({
                "data": [],
                "meta": { "skipped": [null] }
            }),
            json!({
                "data": [{ "id": "431291038", "type": "tracks", "meta": { "itemId": "\t" } }],
                "meta": { "skipped": [null] }
            }),
        ];
        for response in scenarios {
            let server = MockServer::start().await;
            let add_body = json!({"data": [{"id": "431291038", "type": "tracks"}]});
            Mock::given(method("POST"))
                .and(path("/v2/playlists/uuid-add/relationships/items"))
                .and(bearer_token("test-token"))
                .and(query_param("countryCode", "US"))
                .and(body_json(add_body))
                .respond_with(ResponseTemplate::new(200).set_body_json(response.clone()))
                .expect(1)
                .mount(&server)
                .await;

            let (client, _rx) = test_client(&server);
            let err = client
                .add_to_playlist("uuid-add", 431291038)
                .await
                .expect_err("blank itemId / null skipped must not confirm the add");

            match err {
                ApiError::Api { status, message } => {
                    assert_eq!(status, 200);
                    assert!(message.contains("may have added the track"), "{message}");
                    assert!(message.contains("no item id"), "{message}");
                    assert!(
                        message.contains("refresh the playlist's items before retrying"),
                        "{message}"
                    );
                }
                other => panic!("expected Api unconfirmed-add error, got {other:?}"),
            }
            assert_eq!(
                requests_to(&server, "/v2/playlists/uuid-add/relationships/items")
                    .await
                    .len(),
                1
            );
        }
    }

    #[tokio::test]
    async fn add_to_playlist_nonblank_item_id_with_spaces_is_added_as_returned() {
        let server = MockServer::start().await;
        let add_body = json!({"data": [{"id": "431291038", "type": "tracks"}]});
        Mock::given(method("POST"))
            .and(path("/v2/playlists/uuid-add/relationships/items"))
            .and(bearer_token("test-token"))
            .and(query_param("countryCode", "US"))
            .and(body_json(add_body))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "data": [{ "id": "431291038", "type": "tracks", "meta": { "itemId": " item-7 " } }],
                "meta": { "skipped": [] }
            })))
            .expect(1)
            .mount(&server)
            .await;

        let (client, _rx) = test_client(&server);
        let outcome = client
            .add_to_playlist("uuid-add", 431291038)
            .await
            .expect("nonblank itemId with spaces should confirm the add");
        assert_eq!(
            outcome,
            AddOutcome::Added {
                item_id: " item-7 ".to_owned()
            }
        );
    }

    #[tokio::test]
    async fn create_playlist_redirect_308_is_outcome_unknown_not_replayed() {
        let server = MockServer::start().await;
        let redirect_target = format!("{}/redirected-create-308", server.uri());
        Mock::given(method("POST"))
            .and(path("/v2/playlists"))
            .and(bearer_token("test-token"))
            .and(query_param("countryCode", "US"))
            .respond_with(ResponseTemplate::new(308).insert_header("Location", redirect_target))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/redirected-create-308"))
            .respond_with(ResponseTemplate::new(403).set_body_json(json!({
                "errors": [{ "detail": "Forbidden by policy" }]
            })))
            .mount(&server)
            .await;

        let (client, _rx) = test_client(&server);
        let err = client
            .create_playlist("Road Trip")
            .await
            .expect_err("a 308 redirect must be surfaced, not replayed");

        match err {
            ApiError::Transport(message) => {
                assert!(
                    message.contains("create_playlist: outcome unknown"),
                    "{message}"
                );
                assert!(
                    message.contains("refresh playlists before retrying"),
                    "{message}"
                );
                assert!(message.contains("308"), "status missing: {message}");
                assert!(message.contains("not replayed"), "{message}");
                assert!(message.contains("redirect"), "{message}");
                assert!(!message.contains("127.0.0.1"), "URL leaked: {message}");
            }
            other => panic!("expected Transport outcome-unknown error, got {other:?}"),
        }
        assert_eq!(
            requests_to(&server, "/v2/playlists").await.len(),
            1,
            "only the original create POST is attempted"
        );
        assert!(
            requests_to(&server, "/redirected-create-308")
                .await
                .is_empty(),
            "the redirect target must receive zero requests"
        );
        assert!(
            requests_to(&server, "/oauth2/token").await.is_empty(),
            "a redirect must not trigger a token refresh"
        );
    }

    #[tokio::test]
    async fn add_to_playlist_redirect_308_is_outcome_unknown_not_replayed() {
        let server = MockServer::start().await;
        let redirect_target = format!("{}/redirected-add-308", server.uri());
        Mock::given(method("POST"))
            .and(path("/v2/playlists/uuid-add/relationships/items"))
            .and(bearer_token("test-token"))
            .and(query_param("countryCode", "US"))
            .respond_with(ResponseTemplate::new(308).insert_header("Location", redirect_target))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/redirected-add-308"))
            .respond_with(ResponseTemplate::new(403).set_body_json(json!({
                "errors": [{ "detail": "Forbidden by policy" }]
            })))
            .mount(&server)
            .await;

        let (client, _rx) = test_client(&server);
        let err = client
            .add_to_playlist("uuid-add", 431291038)
            .await
            .expect_err("a 308 redirect must be surfaced, not replayed");

        match err {
            ApiError::Transport(message) => {
                assert!(
                    message.contains("add_to_playlist: outcome unknown"),
                    "{message}"
                );
                assert!(
                    message.contains("refresh the playlist's items before retrying"),
                    "{message}"
                );
                assert!(message.contains("308"), "status missing: {message}");
                assert!(message.contains("not replayed"), "{message}");
                assert!(message.contains("redirect"), "{message}");
                assert!(!message.contains("127.0.0.1"), "URL leaked: {message}");
            }
            other => panic!("expected Transport outcome-unknown error, got {other:?}"),
        }
        assert_eq!(
            requests_to(&server, "/v2/playlists/uuid-add/relationships/items")
                .await
                .len(),
            1
        );
        assert!(requests_to(&server, "/redirected-add-308").await.is_empty());
        assert!(requests_to(&server, "/oauth2/token").await.is_empty());
    }

    #[tokio::test]
    async fn direct_403_playlist_mutations_stay_ordinary_api_rejections() {
        fn assert_ordinary_forbidden(err: ApiError) {
            match err {
                ApiError::Api { status, message } => {
                    assert_eq!(status, 403);
                    assert!(message.contains("Forbidden direct"), "{message}");
                    assert!(!message.contains("outcome unknown"), "{message}");
                    assert!(!message.contains("refresh"), "{message}");
                }
                other => panic!("expected ordinary Api 403, got {other:?}"),
            }
        }

        let server = MockServer::start().await;
        let forbidden = || {
            ResponseTemplate::new(403)
                .set_body_json(json!({"errors": [{"detail": "Forbidden direct"}]}))
        };
        for (verb, path_value) in [
            ("POST", "/v2/playlists"),
            ("POST", "/v2/playlists/uuid-add/relationships/items"),
            ("DELETE", "/v2/playlists/uuid-del"),
            ("DELETE", "/v2/playlists/uuid-rem/relationships/items"),
            ("PATCH", "/v2/playlists/uuid-mov/relationships/items"),
            ("PATCH", "/v2/playlists/uuid-ren"),
            ("POST", "/v2/userCollectionPlaylists/me/relationships/items"),
        ] {
            Mock::given(method(verb))
                .and(path(path_value))
                .and(bearer_token("test-token"))
                .and(query_param("countryCode", "US"))
                .respond_with(forbidden())
                .expect(1)
                .mount(&server)
                .await;
        }

        let (client, _rx) = test_client(&server);
        assert_ordinary_forbidden(
            client
                .create_playlist("Road Trip")
                .await
                .expect_err("direct 403 create"),
        );
        assert_ordinary_forbidden(
            client
                .add_to_playlist("uuid-add", 431291038)
                .await
                .expect_err("direct 403 add"),
        );
        assert_ordinary_forbidden(
            client
                .delete_playlist("uuid-del")
                .await
                .expect_err("direct 403 delete"),
        );
        assert_ordinary_forbidden(
            client
                .remove_from_playlist("uuid-rem", 431291038, "item-1")
                .await
                .expect_err("direct 403 remove"),
        );
        assert_ordinary_forbidden(
            client
                .move_in_playlist("uuid-mov", 431291038, "item-1", None)
                .await
                .expect_err("direct 403 move"),
        );
        assert_ordinary_forbidden(
            client
                .rename_playlist("uuid-ren", "New Name")
                .await
                .expect_err("direct 403 rename"),
        );
        assert_ordinary_forbidden(
            client
                .set_playlist_saved("uuid-save", true)
                .await
                .expect_err("direct 403 save"),
        );
    }

    #[tokio::test]
    async fn rename_playlist_401_rebuilds_country_query_after_refresh() {
        let server = MockServer::start().await;
        let rename = json!({
            "data": { "id": "uuid-ren", "type": "playlists", "attributes": { "name": "New Name" } }
        });
        Mock::given(method("PATCH"))
            .and(path("/v2/playlists/uuid-ren"))
            .and(bearer_token("test-token"))
            .and(query_param("countryCode", "US"))
            .and(body_json(rename.clone()))
            .respond_with(
                ResponseTemplate::new(401)
                    .set_body_json(json!({"errors": [{"detail": "Token expired"}]})),
            )
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/oauth2/token"))
            .and(basic_auth("cid", "csecret"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "access_token": "fresh-access",
                "refresh_token": "refresh-2",
                "expires_in": 3600
            })))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/v1/sessions"))
            .and(bearer_token("fresh-access"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "sessionId": "sess-new",
                "userId": 7,
                "countryCode": "UY"
            })))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("PATCH"))
            .and(path("/v2/playlists/uuid-ren"))
            .and(bearer_token("fresh-access"))
            .and(query_param("countryCode", "UY"))
            .and(body_json(rename))
            .respond_with(ResponseTemplate::new(200))
            .expect(1)
            .mount(&server)
            .await;

        let (client, mut rx) = test_client(&server);
        client
            .rename_playlist("uuid-ren", "New Name")
            .await
            .expect("a direct 401 rename should refresh once and retry");

        assert_eq!(requests_to(&server, "/oauth2/token").await.len(), 1);
        let patches = requests_to(&server, "/v2/playlists/uuid-ren").await;
        assert_eq!(patches.len(), 2);
        assert_eq!(query_values(&patches[0], "countryCode"), ["US"]);
        assert_eq!(
            query_values(&patches[1], "countryCode"),
            ["UY"],
            "the retried PATCH must use the refreshed country code"
        );
        let update = rx.try_recv().expect("refresh emits token update");
        assert_eq!(update.access_token, "fresh-access");
    }

    #[tokio::test]
    async fn rename_playlist_proactive_refresh_uses_refreshed_country_on_first_attempt() {
        use chrono::{TimeDelta, Utc};

        let server = MockServer::start().await;
        let rename = json!({
            "data": { "id": "uuid-ren", "type": "playlists", "attributes": { "name": "New Name" } }
        });
        Mock::given(method("POST"))
            .and(path("/oauth2/token"))
            .and(basic_auth("cid", "csecret"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "access_token": "fresh-access",
                "refresh_token": "refresh-2",
                "expires_in": 3600
            })))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/v1/sessions"))
            .and(bearer_token("fresh-access"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "sessionId": "sess-new",
                "userId": 7,
                "countryCode": "UY"
            })))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("PATCH"))
            .and(path("/v2/playlists/uuid-ren"))
            .and(bearer_token("fresh-access"))
            .and(query_param("countryCode", "UY"))
            .and(body_json(rename))
            .respond_with(ResponseTemplate::new(200))
            .expect(1)
            .mount(&server)
            .await;

        let mut cfg = test_config();
        cfg.expires_at = Some((Utc::now() + TimeDelta::seconds(10)).to_rfc3339());
        let (tx, _rx) = unbounded_channel();
        let client = ApiClient::new(&cfg, endpoints_for(&server), tx);

        client
            .rename_playlist("uuid-ren", "New Name")
            .await
            .expect("proactive refresh should happen before the first attempt");

        let patches = requests_to(&server, "/v2/playlists/uuid-ren").await;
        assert_eq!(patches.len(), 1);
        assert_eq!(
            query_values(&patches[0], "countryCode"),
            ["UY"],
            "the first attempt already carries the refreshed country code"
        );
        assert_eq!(requests_to(&server, "/oauth2/token").await.len(), 1);
    }

    async fn raw_client(response: Option<String>) -> (ApiClient, tokio::task::JoinHandle<()>) {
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

    fn assert_outcome_unknown(err: ApiError, operation: &str, recovery: &str) {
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

    fn assert_plain_connect_transport(err: ApiError) {
        match err {
            ApiError::Transport(message) => {
                assert!(!message.contains("outcome unknown"), "{message}");
                assert!(!message.contains("refresh"), "{message}");
            }
            other => panic!("expected plain Transport connect error, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn one_shot_playlist_mutations_lost_response_report_outcome_unknown() {
        let (client, task) = raw_client(None).await;
        let err = client
            .delete_playlist("uuid-del")
            .await
            .expect_err("lost response for delete");
        assert_outcome_unknown(err, "delete_playlist", "refresh playlists before retrying");
        task.await.expect("raw listener");

        let (client, task) = raw_client(None).await;
        let err = client
            .remove_from_playlist("uuid-rem", 431291038, "item-1")
            .await
            .expect_err("lost response for remove");
        assert_outcome_unknown(
            err,
            "remove_from_playlist",
            "refresh the playlist's items before retrying",
        );
        task.await.expect("raw listener");

        let (client, task) = raw_client(None).await;
        let err = client
            .move_in_playlist("uuid-mov", 431291038, "item-1", Some("item-before"))
            .await
            .expect_err("lost response for move");
        assert_outcome_unknown(
            err,
            "move_in_playlist",
            "refresh the playlist's items before retrying",
        );
        task.await.expect("raw listener");

        let (client, task) = raw_client(None).await;
        let err = client
            .rename_playlist("uuid-ren", "New Name")
            .await
            .expect_err("lost response for rename");
        assert_outcome_unknown(err, "rename_playlist", "refresh playlists before retrying");
        task.await.expect("raw listener");

        let (client, task) = raw_client(None).await;
        let err = client
            .set_playlist_saved("uuid-save", true)
            .await
            .expect_err("lost response for save");
        assert_outcome_unknown(
            err,
            "set_playlist_saved",
            "refresh playlists before retrying",
        );
        task.await.expect("raw listener");
    }

    #[tokio::test]
    async fn one_shot_playlist_mutations_truncated_success_body_report_outcome_unknown() {
        let truncated = "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 100\r\nConnection: close\r\n\r\n{\"ok\":".to_owned();

        let (client, task) = raw_client(Some(truncated.clone())).await;
        let err = client
            .delete_playlist("uuid-del")
            .await
            .expect_err("truncated success for delete");
        assert_outcome_unknown(err, "delete_playlist", "refresh playlists before retrying");
        task.await.expect("raw listener");

        let (client, task) = raw_client(Some(truncated.clone())).await;
        let err = client
            .remove_from_playlist("uuid-rem", 431291038, "item-1")
            .await
            .expect_err("truncated success for remove");
        assert_outcome_unknown(
            err,
            "remove_from_playlist",
            "refresh the playlist's items before retrying",
        );
        task.await.expect("raw listener");

        let (client, task) = raw_client(Some(truncated)).await;
        let err = client
            .move_in_playlist("uuid-mov", 431291038, "item-1", None)
            .await
            .expect_err("truncated success for move");
        assert_outcome_unknown(
            err,
            "move_in_playlist",
            "refresh the playlist's items before retrying",
        );
        task.await.expect("raw listener");
    }

    #[tokio::test]
    async fn one_shot_playlist_mutations_connect_refused_stay_plain_transport() {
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

        assert_plain_connect_transport(
            client
                .delete_playlist("uuid-del")
                .await
                .expect_err("connect refused delete"),
        );
        assert_plain_connect_transport(
            client
                .remove_from_playlist("uuid-rem", 431291038, "item-1")
                .await
                .expect_err("connect refused remove"),
        );
        assert_plain_connect_transport(
            client
                .move_in_playlist("uuid-mov", 431291038, "item-1", Some("item-before"))
                .await
                .expect_err("connect refused move"),
        );
        assert_plain_connect_transport(
            client
                .rename_playlist("uuid-ren", "New Name")
                .await
                .expect_err("connect refused rename"),
        );
        assert_plain_connect_transport(
            client
                .set_playlist_saved("uuid-save", false)
                .await
                .expect_err("connect refused unsave"),
        );
    }

    #[test]
    fn playlist_tracks_resolve_album_covers_from_included_albums_and_artworks() {
        let included = json!([
            {"id": "1", "type": "tracks", "attributes": {"title": "Track", "duration": "PT1M"},
             "relationships": {"albums": {"data": [{"id": "55", "type": "albums"}]}}},
            {"id": "55", "type": "albums",
             "attributes": {"title": "Discovery", "releaseDate": "2001-03-12", "numberOfTracks": 14},
             "relationships": {"coverArt": {"data": [{"id": "art-55", "type": "artworks"}]}}},
            {"id": "art-55", "type": "artworks", "attributes": {"mediaType": "IMAGE", "files": [
                {"href": "https://resources.tidal.com/images/55/160x160.jpg", "meta": {"width": 160, "height": 160}},
                {"href": "https://resources.tidal.com/images/55/320x320.jpg", "meta": {"width": 320, "height": 320}}
            ]}}
        ]);
        let page = parse_playlist_page(
            &json!({
                "data": {"id": "p", "type": "playlists", "attributes": {"numberOfItems": 1},
                    "relationships": {"items": {"data": [
                        {"id": "1", "type": "tracks", "meta": {"itemId": "i1"}}
                    ]}}},
                "included": included.clone()
            }),
            Some("p"),
        );
        assert_eq!(
            page.tracks[0].cover(),
            Some("https://resources.tidal.com/images/55/320x320.jpg")
        );
        let album = page.tracks[0].album.as_ref().expect("album metadata");
        assert_eq!(album.release_date.as_deref(), Some("2001-03-12"));
        assert_eq!(album.number_of_tracks, Some(14));

        let relationship = parse_track_relationship_items(&json!({
            "data": [{"id": "1", "type": "tracks", "meta": {"itemId": "i1"}}],
            "included": included
        }));
        assert_eq!(
            relationship[0].cover(),
            Some("https://resources.tidal.com/images/55/320x320.jpg")
        );
    }
}
