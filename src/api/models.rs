//! Tidal data models and display helpers.

use std::collections::HashSet;

use serde::{Deserialize, Serialize};

pub const OPENAPI_BASE_V2: &str = "https://openapi.tidal.com/v2";

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct ArtistRef {
    /// Numeric Tidal artist id when the source relationship carried one.
    #[serde(default)]
    pub id: Option<u64>,
    #[serde(default)]
    pub name: String,
}

impl ArtistRef {
    /// Numeric Tidal artist id when known (`None` for zero/absent ids).
    pub fn artist_id(&self) -> Option<u64> {
        self.id.filter(|id| *id != 0)
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct MediaMetadata {
    #[serde(default)]
    pub tags: Vec<String>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Album {
    #[serde(default)]
    pub id: u64,
    #[serde(default)]
    pub title: String,
    #[serde(rename = "numberOfTracks", default)]
    pub number_of_tracks: Option<u32>,
    #[serde(rename = "releaseDate", default)]
    pub release_date: Option<String>,
    #[serde(default)]
    pub cover: Option<String>,
    #[serde(default)]
    pub artist: Option<ArtistRef>,
    #[serde(rename = "mediaMetadata", default)]
    pub media_metadata: Option<MediaMetadata>,
    #[serde(default)]
    pub added_at: Option<String>,
    #[serde(default)]
    pub album_type: Option<String>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Track {
    #[serde(default)]
    pub id: u64,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub duration: u32,
    #[serde(default)]
    pub artist: Option<ArtistRef>,
    #[serde(default)]
    pub artists: Vec<ArtistRef>,
    #[serde(default)]
    pub album: Option<Album>,
    #[serde(rename = "mediaMetadata", default)]
    pub media_metadata: Option<MediaMetadata>,
    #[serde(default)]
    pub added_at: Option<String>,
    #[serde(default)]
    pub playlist_item_id: Option<String>,
    #[serde(default)]
    pub track_number: Option<u32>,
    #[serde(default)]
    pub disc_number: Option<u32>,
}

impl Track {
    /// First entry of `artists`, falling back to the single `artist` field.
    pub fn artist_name(&self) -> &str {
        self.artists
            .first()
            .or(self.artist.as_ref())
            .map(|artist| artist.name.as_str())
            .unwrap_or("")
    }

    /// All artists joined with `, `, falling back to [`Track::artist_name`].
    pub fn artist_names(&self) -> String {
        if self.artists.is_empty() {
            self.artist_name().to_owned()
        } else {
            self.artists
                .iter()
                .map(|artist| artist.name.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        }
    }

    pub fn album_title(&self) -> &str {
        self.album
            .as_ref()
            .map(|album| album.title.as_str())
            .unwrap_or("")
    }

    pub fn album_id(&self) -> Option<u64> {
        self.album.as_ref().map(|album| album.id)
    }

    pub fn cover(&self) -> Option<&str> {
        self.album.as_ref().and_then(|album| album.cover.as_deref())
    }

    /// Primary navigable artist: first credited artist carrying a valid Tidal
    /// id, falling back to the single `artist` field.
    pub fn artist_target(&self) -> Option<(u64, String)> {
        self.artists
            .iter()
            .chain(self.artist.iter())
            .find_map(|artist| artist.artist_id().map(|id| (id, artist.name.clone())))
    }

    /// Numeric Tidal id of the primary artist when known.
    pub fn primary_artist_id(&self) -> Option<u64> {
        self.artist_target().map(|(id, _)| id)
    }

    /// Duration as `m:ss`.
    pub fn duration_display(&self) -> String {
        let minutes = self.duration / 60;
        let seconds = self.duration % 60;
        format!("{minutes}:{seconds:02}")
    }

    pub fn quality_badge(&self) -> Option<&'static str> {
        quality_badge_for_tags(tags_of(&self.media_metadata))
    }

    pub fn share_url(&self) -> String {
        format!("https://tidal.com/browse/track/{}", self.id)
    }
}

impl Album {
    pub fn artist_name(&self) -> &str {
        self.artist
            .as_ref()
            .map(|artist| artist.name.as_str())
            .unwrap_or("")
    }

    pub fn quality_badge(&self) -> Option<&'static str> {
        quality_badge_for_tags(tags_of(&self.media_metadata))
    }

    pub fn share_url(&self) -> String {
        format!("https://tidal.com/browse/album/{}", self.id)
    }
}

fn tags_of(metadata: &Option<MediaMetadata>) -> &[String] {
    metadata
        .as_ref()
        .map(|metadata| metadata.tags.as_slice())
        .unwrap_or(&[])
}

#[allow(dead_code)]
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Artist {
    #[serde(default)]
    pub id: u64,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub added_at: Option<String>,
    #[serde(default)]
    pub picture: Option<String>,
}

#[allow(dead_code)]
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct ArtistProfile {
    pub id: u64,
    pub name: String,
    pub picture: Option<String>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Playlist {
    #[serde(default)]
    pub uuid: String,
    #[serde(default)]
    pub title: String,
    #[serde(rename = "numberOfTracks", default)]
    pub number_of_tracks: Option<u32>,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub cover: Option<String>,
    #[serde(default)]
    pub added_at: Option<String>,
    #[serde(rename = "playlistType", default)]
    pub playlist_type: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PlaylistKind {
    Yours,
    Tidal,
    User,
    Mix,
    Other,
}

impl Playlist {
    /// Ownership outranks `playlistType`: a playlist the user owns is always
    /// [`PlaylistKind::Yours`], even when Tidal labels it `USER`.
    pub fn kind(&self, owned_ids: &HashSet<String>) -> PlaylistKind {
        if owned_ids.contains(&self.uuid) {
            return PlaylistKind::Yours;
        }
        match self.playlist_type.as_deref() {
            Some("TIDAL") | Some("EDITORIAL") => PlaylistKind::Tidal,
            Some("MIX") => PlaylistKind::Mix,
            Some("USER") => PlaylistKind::User,
            _ => PlaylistKind::Other,
        }
    }
}

/// Favorites/follows collection payloads distinguish authoritative
/// relationship membership (`member_ids`) from renderable rows: Tidal can
/// return a relationship item whose included object is missing or unparseable,
/// which still proves the account membership.
#[derive(Clone, Debug, Default)]
pub struct FavoriteTracks {
    pub tracks: Vec<Track>,
    pub member_ids: HashSet<u64>,
}

#[derive(Clone, Debug, Default)]
pub struct FavoriteAlbums {
    pub albums: Vec<Album>,
    pub member_ids: HashSet<u64>,
}

#[derive(Clone, Debug, Default)]
pub struct FavoriteArtists {
    pub artists: Vec<Artist>,
    pub member_ids: HashSet<u64>,
}

#[allow(dead_code)]
#[derive(Clone, Debug, PartialEq)]
pub enum AddOutcome {
    Added { item_id: String },
    Skipped { reason: String },
}

#[derive(Clone, Debug, Default, Deserialize)]
pub struct LyricsResponse {
    pub lyrics: Option<String>,
    pub subtitles: Option<String>,
}

#[allow(dead_code)]
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct DeliveredQuality {
    pub bit_depth: Option<i32>,
    pub sample_rate: Option<i32>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum StreamCodec {
    Flac,
    Aac,
}

impl StreamCodec {
    /// File extension used when caching/downloading the stream.
    pub fn ext(self) -> &'static str {
        match self {
            StreamCodec::Flac => "flac",
            StreamCodec::Aac => "m4a",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum StreamTier {
    Lossless,
    High,
}

#[allow(dead_code)]
#[derive(Clone, Debug, PartialEq)]
pub struct StreamInfo {
    pub urls: Vec<String>,
    pub codec: StreamCodec,
    pub tier: StreamTier,
    pub delivered: DeliveredQuality,
}

#[allow(dead_code)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SearchKind {
    Tracks,
    Albums,
    Artists,
    Playlists,
}

#[allow(dead_code)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AlbumKind {
    Albums,
    Eps,
    Singles,
}

#[allow(dead_code)]
#[derive(Clone, Debug, Default)]
pub struct SearchPage<T> {
    pub items: Vec<T>,
    pub next: Option<String>,
    pub total: Option<u32>,
}

#[allow(dead_code)]
#[derive(Clone, Debug, Default)]
pub struct PlaylistPage {
    pub tracks: Vec<Track>,
    pub total: u32,
    /// Continuation link for the next page. Pass this value back unchanged as
    /// the `next` argument of `get_playlist_tracks`; it is a link (playlist
    /// relationship path, possibly carrying `page[cursor]`), never a raw cursor.
    pub next: Option<String>,
    pub description: Option<String>,
    pub cover: Option<String>,
}

/// Direct CDN URL for a cover image at `px`×`px`.
///
/// `cover` may already be a full `http(s)` URL (v2 endpoints) or a dashed
/// resource id that maps onto the CDN path (`a-b-c` -> `a/b/c/<px>x<px>.jpg`).
pub fn cover_art_url(cover: &str, px: u32) -> String {
    if cover.starts_with("http://") || cover.starts_with("https://") {
        return cover.to_owned();
    }
    let path = cover.replace('-', "/");
    format!("https://resources.tidal.com/images/{path}/{px}x{px}.jpg")
}

/// Badge for a `mediaMetadata.tags` set: hi-res outranks plain lossless.
pub fn quality_badge_for_tags(tags: &[String]) -> Option<&'static str> {
    let has = |tag: &str| tags.iter().any(|candidate| candidate == tag);
    if has("HIRES_LOSSLESS") {
        Some("MAX")
    } else if has("LOSSLESS") {
        Some("HI-FI")
    } else {
        None
    }
}
