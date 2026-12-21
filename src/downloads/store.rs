//! Persistent downloads index, Windows-safe path generation and audio tags.
//!
//! Pure storage layer consumed by the download worker (Task 19): every entry
//! records the root folder it was downloaded into and resolves against that
//! root, never against the current `prefs.download_dir`. Corrupt indexes are
//! quarantined via [`crate::config::quarantine`] and fall back to empty.
#![allow(dead_code)] // Consumed by the download worker and UI (Task 19).

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};

use anyhow::Context as _;
use lofty::config::WriteOptions;
use lofty::file::TaggedFileExt;
use lofty::picture::{MimeType, Picture, PictureType};
use lofty::probe::Probe;
use lofty::tag::{ItemKey, Tag, TagExt, TagType};
use serde::{Deserialize, Serialize};

use crate::api::models::{StreamCodec, Track};

/// One downloaded track. `root` is the downloads folder chosen when the track
/// was downloaded; `rel_path` is relative to that root.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct DownloadEntry {
    pub track_id: u64,
    pub root: PathBuf,
    pub rel_path: PathBuf,
    pub title: String,
    pub artists: String,
    pub album: String,
    pub album_id: Option<u64>,
    pub cover: Option<String>,
    pub duration: u32,
    pub codec: StreamCodec,
    pub bit_depth: Option<i32>,
    pub sample_rate: Option<i32>,
    pub bytes: u64,
    pub downloaded_at: String,
}

impl DownloadEntry {
    /// Absolute location of the downloaded file under the entry's own root.
    pub fn absolute_path(&self) -> PathBuf {
        self.root.join(&self.rel_path)
    }
}

/// The downloads index persisted as `downloads.json`.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct DownloadIndex {
    pub entries: BTreeMap<u64, DownloadEntry>,
}

impl DownloadIndex {
    /// Loads the index from `path`. A missing file yields an empty index; an
    /// unreadable or invalid file (garbage, wrong types, truncated) is logged
    /// with a sanitised reason, quarantined via [`crate::config::quarantine`]
    /// and treated as empty. Never panics and never deletes downloaded files.
    pub fn load(path: &Path) -> Self {
        let bytes = match std::fs::read(path) {
            Ok(bytes) => bytes,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Self::default(),
            Err(err) => {
                tracing::warn!(
                    reason = ?err.kind(),
                    "no se pudo leer downloads.json; se intenta cuarentena"
                );
                let _ = crate::config::quarantine(path);
                return Self::default();
            }
        };
        match serde_json::from_slice::<Self>(&bytes) {
            Ok(index) => index,
            Err(err) => {
                tracing::warn!(
                    reason = %format!(
                        "downloads.json inválido (clase {:?}, línea {}, columna {})",
                        err.classify(),
                        err.line(),
                        err.column()
                    ),
                    "índice de descargas corrupto; se cuarentena"
                );
                let _ = crate::config::quarantine(path);
                Self::default()
            }
        }
    }

    /// Writes the index as pretty JSON atomically (temp file + rename).
    pub fn save(&self, path: &Path) -> anyhow::Result<()> {
        let mut bytes = serde_json::to_vec_pretty(self)
            .context("no se pudo serializar el índice de descargas")?;
        bytes.push(b'\n');
        crate::config::atomic_write(path, &bytes)
    }

    pub fn get(&self, track_id: u64) -> Option<&DownloadEntry> {
        self.entries.get(&track_id)
    }

    pub fn insert(&mut self, entry: DownloadEntry) {
        self.entries.insert(entry.track_id, entry);
    }

    pub fn remove(&mut self, track_id: u64) -> Option<DownloadEntry> {
        self.entries.remove(&track_id)
    }

    /// Removes entries whose `absolute_path()` no longer exists as a file and
    /// returns the removed track ids in ascending order.
    pub fn prune_missing(&mut self) -> Vec<u64> {
        let mut removed = Vec::new();
        self.entries.retain(|track_id, entry| {
            if entry.absolute_path().is_file() {
                true
            } else {
                removed.push(*track_id);
                false
            }
        });
        removed.sort_unstable();
        removed
    }
}

/// Maximum characters kept in one sanitised path component.
pub const MAX_COMPONENT_CHARS: usize = 80;

/// Maximum collision suffix attempts tried by [`unique_target_path`] before
/// returning the last candidate.
pub const MAX_COLLISION_ATTEMPTS: u64 = 10_000;

/// True for the Windows-forbidden `<>:"/\|?*` set and C0 control characters
/// (`< 0x20`). Unicode, emoji and other characters are kept untouched.
fn is_illegal_filename_char(c: char) -> bool {
    matches!(c, '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*') || (c as u32) < 0x20
}

fn trim_trailing_dots_spaces(text: &str) -> &str {
    text.trim_end_matches([' ', '.'])
}

/// Case-insensitive Windows reserved device check: `CON`, `PRN`, `AUX`, `NUL`,
/// `COM1`-`COM9`, `LPT1`-`LPT9`, bare or followed by an extension. The stem
/// before the first dot is compared after trimming trailing spaces/dots, so
/// `CON.txt`, `con .log` and `COM1 ` are all reserved.
fn is_reserved_device_name(name: &str) -> bool {
    let stem = name.split('.').next().unwrap_or("");
    let upper = trim_trailing_dots_spaces(stem).to_ascii_uppercase();
    match upper.as_str() {
        "CON" | "PRN" | "AUX" | "NUL" => true,
        _ => {
            let bytes = upper.as_bytes();
            bytes.len() == 4
                && matches!(&bytes[..3], b"COM" | b"LPT")
                && matches!(bytes[3], b'1'..=b'9')
        }
    }
}

/// Makes `name` safe as a single Windows path component.
///
/// Replaces `<>:"/\|?*` and control characters (`< 0x20`) with `_`, trims
/// trailing dots/spaces, prefixes `_` to reserved Windows device names
/// (case-insensitive, bare or with extension), truncates to
/// [`MAX_COMPONENT_CHARS`] characters on a char boundary and falls back to `_`
/// when nothing remains. Unicode and emoji are preserved.
pub fn sanitize_component(name: &str) -> String {
    let replaced: String = name
        .chars()
        .map(|c| if is_illegal_filename_char(c) { '_' } else { c })
        .collect();
    let mut cleaned = trim_trailing_dots_spaces(&replaced).to_owned();
    if is_reserved_device_name(&cleaned) {
        cleaned.insert(0, '_');
    }
    if cleaned.chars().count() > MAX_COMPONENT_CHARS {
        cleaned = cleaned.chars().take(MAX_COMPONENT_CHARS).collect();
        // Cutting on a char boundary can expose trailing spaces/dots or a
        // reserved stem once the tail is gone: re-clean so the truncated name
        // stays safe on Windows.
        let trimmed_len = trim_trailing_dots_spaces(&cleaned).len();
        if trimmed_len != cleaned.len() {
            cleaned.truncate(trimmed_len);
        }
        if is_reserved_device_name(&cleaned) {
            cleaned.insert(0, '_');
        }
    }
    if cleaned.is_empty() {
        "_".to_owned()
    } else {
        cleaned
    }
}

fn fallback_label(raw: &str, fallback: &str) -> String {
    if raw.trim().is_empty() {
        fallback.to_owned()
    } else {
        sanitize_component(raw)
    }
}

/// Relative download path for `track` in a single-disc layout.
pub fn track_rel_path(track: &Track, codec: StreamCodec) -> PathBuf {
    track_rel_path_with_disc(track, codec, false)
}

/// Relative download path for `track`:
/// `<artist>/<album>/<nn:02> - <title>.<ext>`, or
/// `<artist>/<album>/<disc>-<nn:02> - <title>.<ext>` when `multi_disc` is set.
pub fn track_rel_path_with_disc(track: &Track, codec: StreamCodec, multi_disc: bool) -> PathBuf {
    let artist = fallback_label(track.artist_name(), "Unknown Artist");
    let album = fallback_label(track.album_title(), "Unknown Album");
    let title = sanitize_component(&track.title);
    let track_number = track.track_number.unwrap_or(0);
    let file_name = if multi_disc {
        let disc = track.disc_number.unwrap_or(1);
        format!("{disc}-{track_number:02} - {title}.{}", codec.ext())
    } else {
        format!("{track_number:02} - {title}.{}", codec.ext())
    };
    PathBuf::from(artist).join(album).join(file_name)
}

/// `rel` with `suffix` inserted between its file stem and final extension.
fn with_name_suffix(root: &Path, rel: &Path, suffix: &str) -> PathBuf {
    let Some(file_name) = rel.file_name() else {
        return root.join(rel);
    };
    let stem = rel.file_stem().unwrap_or(file_name);
    let mut new_name = OsString::new();
    new_name.push(stem);
    new_name.push(suffix);
    if let Some(ext) = rel.extension() {
        new_name.push(".");
        new_name.push(ext);
    }
    match rel.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => root.join(parent).join(new_name),
        _ => root.join(new_name),
    }
}

/// Returns `root.join(rel)` or, when that path already exists, a sibling with
/// ` (<track_id>)`, ` (<track_id>-2)`, ` (<track_id>-3)`, ... inserted before
/// the extension.
pub fn unique_target_path(
    root: &Path,
    rel: &Path,
    track_id: u64,
    exists: impl Fn(&Path) -> bool,
) -> PathBuf {
    let base = root.join(rel);
    if rel.file_name().is_none() || !exists(&base) {
        return base;
    }
    let mut last = base;
    for attempt in 1..=MAX_COLLISION_ATTEMPTS {
        let suffix = if attempt == 1 {
            format!(" ({track_id})")
        } else {
            format!(" ({track_id}-{attempt})")
        };
        let candidate = with_name_suffix(root, rel, &suffix);
        if !exists(&candidate) {
            return candidate;
        }
        last = candidate;
    }
    // Bounded so a pathological `exists` closure cannot hang the worker.
    last
}

/// Staging path used while downloading: `target` with `.part` appended to its
/// file name.
pub fn part_path(target: &Path) -> PathBuf {
    let mut name: OsString = target.as_os_str().to_os_string();
    name.push(".part");
    PathBuf::from(name)
}

fn is_orphan_part_name(name: &OsStr) -> bool {
    let lower = name.to_string_lossy().to_ascii_lowercase();
    lower.ends_with(".flac.part") || lower.ends_with(".m4a.part")
}

fn remove_part_file(path: &Path, removed: &mut Vec<PathBuf>) {
    if std::fs::remove_file(path).is_ok() {
        removed.push(path.to_path_buf());
    }
}

fn collect_orphan_parts(root: &Path, removed: &mut Vec<PathBuf>) {
    let mut pending = vec![root.to_path_buf()];
    while let Some(dir) = pending.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let Ok(file_type) = entry.file_type() else {
                continue;
            };
            // Never follow or delete symlinks/junctions (avoids cycles and
            // touching files outside the walked folder).
            if file_type.is_symlink() {
                continue;
            }
            let path = entry.path();
            if file_type.is_dir() {
                pending.push(path);
            } else if file_type.is_file() && is_orphan_part_name(&entry.file_name()) {
                remove_part_file(&path, removed);
            }
        }
    }
}

/// Removes orphan staging files: `<absolute_path>.part` for every index entry,
/// plus files ending in `.flac.part`/`.m4a.part` found by walking `current_dir`
/// and every entry root. Returns the removed paths in sorted order.
pub fn cleanup_orphan_parts(index: &DownloadIndex, current_dir: &Path) -> Vec<PathBuf> {
    let mut removed = Vec::new();
    for entry in index.entries.values() {
        remove_part_file(&part_path(&entry.absolute_path()), &mut removed);
    }
    let mut roots = BTreeSet::new();
    roots.insert(current_dir.to_path_buf());
    for entry in index.entries.values() {
        roots.insert(entry.root.clone());
    }
    for root in roots {
        collect_orphan_parts(&root, &mut removed);
    }
    removed.sort();
    removed.dedup();
    removed
}

fn push_text_item(tag: &mut Tag, key: ItemKey, value: &str) {
    if !value.is_empty() {
        let _ = tag.insert_text(key, value.to_owned());
    }
}

/// First four ASCII digits of `release_date` (e.g. `2013-05-17` -> `2013`),
/// rejecting longer digit runs and non-date strings.
fn release_year(release_date: &str) -> Option<&str> {
    let date = release_date.trim();
    let bytes = date.as_bytes();
    if bytes.len() < 4 || !bytes[..4].iter().all(|b| b.is_ascii_digit()) {
        return None;
    }
    if bytes.get(4).is_some_and(|b| b.is_ascii_digit()) {
        return None;
    }
    Some(&date[..4])
}

/// Builds a Vorbis-comments tag from TIDAL track metadata and an optional JPEG
/// cover (embedded as `CoverFront`, `image/jpeg`).
pub fn build_tag(track: &Track, cover_jpeg: Option<&[u8]>) -> Tag {
    let mut tag = Tag::new(TagType::VorbisComments);
    push_text_item(&mut tag, ItemKey::TrackTitle, &track.title);
    let artists = track.artist_names();
    push_text_item(&mut tag, ItemKey::TrackArtist, &artists);
    push_text_item(&mut tag, ItemKey::AlbumTitle, track.album_title());
    push_text_item(&mut tag, ItemKey::AlbumArtist, track.artist_name());
    if let Some(track_number) = track.track_number {
        let _ = tag.insert_text(ItemKey::TrackNumber, track_number.to_string());
    }
    if let Some(disc_number) = track.disc_number {
        let _ = tag.insert_text(ItemKey::DiscNumber, disc_number.to_string());
    }
    if let Some(year) = track
        .album
        .as_ref()
        .and_then(|album| album.release_date.as_deref())
        .and_then(release_year)
    {
        let _ = tag.insert_text(ItemKey::Year, year.to_owned());
    }
    if let Some(bytes) = cover_jpeg.filter(|bytes| !bytes.is_empty()) {
        tag.push_picture(
            Picture::unchecked(bytes.to_vec())
                .pic_type(PictureType::CoverFront)
                .mime_type(MimeType::Jpeg)
                .build(),
        );
    }
    tag
}

/// Writes track metadata (and optional cover) to the audio file at `path`,
/// detecting the container from content so `.part` staging files work.
///
/// Existing items not produced by [`build_tag`] are preserved; items produced
/// by it replace same-key entries and a supplied cover replaces any existing
/// `CoverFront` picture. Without a cover, an embedded front cover is kept.
pub fn write_tags(path: &Path, track: &Track, cover_jpeg: Option<&[u8]>) -> anyhow::Result<()> {
    let built = build_tag(track, cover_jpeg);
    // Scope the read handle so it is closed before `save_to_path` reopens the
    // file for read+write.
    let tag = {
        let probe = Probe::open(path)
            .with_context(|| format!("no se pudo abrir {}", path.display()))?
            .guess_file_type()
            .with_context(|| format!("no se pudo detectar el formato de {}", path.display()))?;
        let tagged = probe
            .read()
            .with_context(|| format!("no se pudo leer como audio {}", path.display()))?;
        let tag_type = tagged.primary_tag_type();
        let mut tag = match tagged.primary_tag() {
            Some(existing) => existing.clone(),
            None => Tag::new(tag_type),
        };
        if tag.tag_type() != tag_type {
            tag.re_map(tag_type);
        }
        for item in built.items() {
            tag.insert(item.clone());
        }
        if let Some(picture) = built.pictures().first() {
            tag.remove_picture_type(PictureType::CoverFront);
            tag.push_picture(picture.clone());
        }
        tag
    };
    tag.save_to_path(path, WriteOptions::default())
        .with_context(|| format!("no se pudieron guardar las etiquetas en {}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::models::{Album, ArtistRef};
    use lofty::file::TaggedFile;
    use lofty::tag::Accessor as _;

    fn write_file(path: &Path, bytes: &[u8]) {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        std::fs::write(path, bytes).unwrap();
    }

    fn entry(track_id: u64, root: &Path, rel_path: impl AsRef<Path>) -> DownloadEntry {
        DownloadEntry {
            track_id,
            root: root.to_path_buf(),
            rel_path: rel_path.as_ref().to_path_buf(),
            title: format!("Title {track_id}"),
            artists: "Artist".into(),
            album: "Album".into(),
            album_id: Some(10),
            cover: Some("cover-id".into()),
            duration: 200,
            codec: StreamCodec::Flac,
            bit_depth: Some(24),
            sample_rate: Some(96_000),
            bytes: 12_345,
            downloaded_at: "2026-12-20T12:34:56+00:00".into(),
        }
    }

    fn sample_track() -> Track {
        Track {
            id: 123,
            title: "Instant Crush".into(),
            duration: 337,
            artist: None,
            artists: vec![
                ArtistRef {
                    id: Some(1),
                    name: "Daft Punk".into(),
                },
                ArtistRef {
                    id: Some(2),
                    name: "Julian Casablancas".into(),
                },
            ],
            album: Some(Album {
                id: 456,
                title: "Random Access Memories".into(),
                number_of_tracks: Some(13),
                release_date: Some("2013-05-17".into()),
                ..Album::default()
            }),
            track_number: Some(5),
            disc_number: Some(1),
            ..Track::default()
        }
    }

    /// Minimal FLAC container accepted by lofty 0.26: the `fLaC` marker, one
    /// last-metadata-block STREAMINFO header (`0x80`, 24-bit length 34 =
    /// `0x000022`) with 34 zero bytes (sample rate 0, 1 channel, 1 bit/sample,
    /// no samples), plus an inert trailing `FAKEAUDIO` sentinel standing in for
    /// frame data so tests can check trailing bytes survive a tag rewrite.
    fn write_minimal_flac(path: &Path) {
        let mut bytes = Vec::new();
        bytes.extend_from_slice(b"fLaC");
        bytes.extend_from_slice(&[0x80, 0x00, 0x00, 0x22]);
        bytes.extend_from_slice(&[0u8; 34]);
        bytes.extend_from_slice(b"FAKEAUDIO");
        write_file(path, &bytes);
    }

    /// Reads a FLAC file by content, so it works for `.part` staging names too.
    fn read_flac(path: &Path) -> TaggedFile {
        Probe::open(path)
            .unwrap()
            .guess_file_type()
            .unwrap()
            .read()
            .unwrap()
    }

    #[test]
    fn sanitize_replaces_illegal_chars_trims_dots_and_spaces() {
        assert_eq!(
            sanitize_component(r#"a<b>c:d"e/f\g|h?i*j"#),
            "a_b_c_d_e_f_g_h_i_j"
        );
        assert_eq!(
            sanitize_component("tab\there\nnew\rline\u{0000}end\u{001f}"),
            "tab_here_new_line_end_"
        );
        assert_eq!(sanitize_component("Song Name. . .  "), "Song Name");
        assert_eq!(sanitize_component("Song..."), "Song");
        assert_eq!(
            sanitize_component("  leading space stays"),
            "  leading space stays"
        );
        assert_eq!(sanitize_component("AC/DC"), "AC_DC");
        assert_eq!(
            sanitize_component(" [Live] (Remix) feat. X "),
            " [Live] (Remix) feat. X"
        );
        // Only trailing dots are trimmed; interior dots and brackets are kept.
        assert_eq!(sanitize_component("a..b"), "a..b");
        // Control characters below 0x20 are replaced; 0x7F is not < 0x20.
        assert_eq!(sanitize_component("name\u{007f}"), "name\u{007f}");
    }

    #[test]
    fn sanitize_handles_reserved_device_names_with_and_without_extension() {
        let reserved_cases = [
            ("CON", "_CON"),
            ("con", "_con"),
            ("Con.txt", "_Con.txt"),
            ("CON.tar.gz", "_CON.tar.gz"),
            ("PRN", "_PRN"),
            ("prn.log", "_prn.log"),
            ("AUX", "_AUX"),
            ("aux.mp3", "_aux.mp3"),
            ("NUL", "_NUL"),
            ("nul.txt", "_nul.txt"),
            ("COM1", "_COM1"),
            ("com1", "_com1"),
            ("COM9", "_COM9"),
            ("COM9.anything", "_COM9.anything"),
            ("LPT1", "_LPT1"),
            ("lpt9", "_lpt9"),
            ("LPT9.txt", "_LPT9.txt"),
            ("COM1 ", "_COM1"),
            ("CON.", "_CON"),
            ("nul. . ", "_nul"),
            ("COM1 .flac", "_COM1 .flac"),
            ("LPT9..txt", "_LPT9..txt"),
        ];
        for (input, expected) in reserved_cases {
            assert_eq!(sanitize_component(input), expected, "input {input:?}");
        }

        let untouched = [
            "COM0",
            "com0.txt",
            "COM10",
            "COM10.txt",
            "LPT0",
            "LPT10",
            "CONS",
            "CONIN$",
            "CONOUT$",
            "NULL",
            "AUXILIARY",
            "PRN_",
            "con_art",
            "COM1a",
            "LPT9x.flac",
        ];
        for input in untouched {
            assert_eq!(
                sanitize_component(input),
                input,
                "input {input:?} is not reserved"
            );
        }
    }

    #[test]
    fn sanitize_preserves_unicode_and_emoji_and_truncates_on_char_boundary() {
        let unicode = "Café — Niño 🎵 日本語 (Live)";
        assert_eq!(sanitize_component(unicode), unicode);
        assert_eq!(sanitize_component("Beyoncé 💿"), "Beyoncé 💿");

        let ascii_long = "a".repeat(100);
        let sanitized = sanitize_component(&ascii_long);
        assert_eq!(sanitized.chars().count(), 80);
        assert_eq!(sanitized, "a".repeat(80));

        let emoji = "🎵".repeat(100);
        let sanitized = sanitize_component(&emoji);
        assert_eq!(sanitized, "🎵".repeat(80));
        assert_eq!(sanitized.chars().count(), 80);
        assert_eq!(sanitized.len(), 80 * 4);
        assert!(std::str::from_utf8(sanitized.as_bytes()).is_ok());

        // 79 ASCII chars + one 2-byte char = 80 chars (81 bytes): untouched.
        let boundary = format!("{}é", "a".repeat(79));
        assert_eq!(boundary.chars().count(), 80);
        assert_eq!(sanitize_component(&boundary), boundary);
        assert_eq!(sanitize_component(&boundary).len(), 81);

        // 79 ASCII + two 2-byte chars = 81 chars: cut on the char boundary.
        let over = format!("{}éé", "a".repeat(79));
        let sanitized = sanitize_component(&over);
        assert_eq!(sanitized.chars().count(), 80);
        assert_eq!(sanitized, format!("{}é", "a".repeat(79)));

        // Multi-byte emoji are never split mid-character: 79 ASCII + 10 emoji
        // cuts after the first whole emoji (80 chars, 83 bytes).
        let mixed = format!("{}{}", "x".repeat(79), "🎵".repeat(10));
        let sanitized = sanitize_component(&mixed);
        assert_eq!(sanitized, format!("{}🎵", "x".repeat(79)));
        assert_eq!(sanitized.chars().count(), 80);
        assert_eq!(sanitized.len(), 83);
    }

    #[test]
    fn sanitize_empty_becomes_underscore() {
        for input in [
            "", " ", "   ", ".", "..", "...", " . . ", "\u{0000}", "\u{001f}",
        ] {
            assert_eq!(sanitize_component(input), "_", "input {input:?}");
        }
        assert_eq!(sanitize_component("\u{0000}\u{0001}"), "__");
    }

    #[test]
    fn sanitize_truncation_keeps_result_windows_safe() {
        // Cutting at 80 leaves a trailing space: it is trimmed again.
        let long = format!("{} tail", "a".repeat(79));
        let sanitized = sanitize_component(&long);
        assert_eq!(sanitized, "a".repeat(79));
        assert!(!sanitized.ends_with([' ', '.']));

        // Cutting exposes a reserved stem ("CON" + 77 spaces = chars 1..=80).
        let reserved_after_cut = format!("CON{}x", " ".repeat(77));
        assert_eq!(sanitize_component(&reserved_after_cut), "_CON");

        // Cutting leaves trailing dots: trimmed again.
        let dotted_cut = format!("{}. next", "b".repeat(79));
        assert_eq!(sanitize_component(&dotted_cut), "b".repeat(79));

        assert_eq!(sanitize_component(&"c".repeat(80)), "c".repeat(80));
        assert_eq!(sanitize_component(&"d".repeat(81)), "d".repeat(80));

        // Prefixing a reserved name happens before truncation, so 80 holds.
        let long_reserved = format!("COM1.{}", "e".repeat(80));
        let sanitized = sanitize_component(&long_reserved);
        assert!(sanitized.starts_with("_COM1."));
        assert_eq!(sanitized.chars().count(), 80);
    }

    #[test]
    fn track_rel_path_single_and_multi_disc_numbering() {
        let track = Track {
            id: 42,
            title: "One: Two?".into(),
            artists: vec![ArtistRef {
                id: Some(1),
                name: "AC/DC".into(),
            }],
            album: Some(Album {
                id: 5,
                title: "Back: In Black".into(),
                ..Album::default()
            }),
            track_number: Some(1),
            disc_number: Some(2),
            ..Track::default()
        };

        let expected_single = PathBuf::from("AC_DC")
            .join("Back_ In Black")
            .join("01 - One_ Two_.flac");
        assert_eq!(track_rel_path(&track, StreamCodec::Flac), expected_single);
        assert_eq!(
            track_rel_path_with_disc(&track, StreamCodec::Flac, false),
            expected_single
        );

        let expected_multi = PathBuf::from("AC_DC")
            .join("Back_ In Black")
            .join("2-01 - One_ Two_.flac");
        assert_eq!(
            track_rel_path_with_disc(&track, StreamCodec::Flac, true),
            expected_multi
        );

        assert_eq!(
            track_rel_path(&track, StreamCodec::Aac),
            PathBuf::from("AC_DC")
                .join("Back_ In Black")
                .join("01 - One_ Two_.m4a")
        );
        assert_eq!(
            track_rel_path_with_disc(&track, StreamCodec::Aac, true),
            PathBuf::from("AC_DC")
                .join("Back_ In Black")
                .join("2-01 - One_ Two_.m4a")
        );

        // Exactly artist / album / file, always relative.
        let components: Vec<_> = track_rel_path_with_disc(&track, StreamCodec::Flac, true)
            .components()
            .map(|c| c.as_os_str().to_os_string())
            .collect();
        assert_eq!(components.len(), 3);
        assert!(track_rel_path(&track, StreamCodec::Flac).is_relative());
    }

    #[test]
    fn track_rel_path_fallbacks_and_codec_extensions() {
        let bare = Track {
            title: "Solo".into(),
            ..Track::default()
        };
        assert_eq!(
            track_rel_path(&bare, StreamCodec::Flac),
            PathBuf::from("Unknown Artist")
                .join("Unknown Album")
                .join("00 - Solo.flac")
        );
        assert_eq!(
            track_rel_path_with_disc(&bare, StreamCodec::Aac, true),
            PathBuf::from("Unknown Artist")
                .join("Unknown Album")
                .join("1-00 - Solo.m4a")
        );

        let blank = Track {
            title: String::new(),
            artists: vec![ArtistRef {
                id: None,
                name: "   ".into(),
            }],
            album: Some(Album {
                title: String::new(),
                ..Album::default()
            }),
            track_number: Some(7),
            disc_number: None,
            ..Track::default()
        };
        assert_eq!(
            track_rel_path(&blank, StreamCodec::Flac),
            PathBuf::from("Unknown Artist")
                .join("Unknown Album")
                .join("07 - _.flac")
        );

        let track = Track {
            title: "Long Player".into(),
            artist: Some(ArtistRef {
                id: None,
                name: "Solo: Act".into(),
            }),
            album: Some(Album {
                title: "Disc: One".into(),
                ..Album::default()
            }),
            track_number: Some(100),
            disc_number: Some(3),
            ..Track::default()
        };
        assert_eq!(
            track_rel_path_with_disc(&track, StreamCodec::Flac, true),
            PathBuf::from("Solo_ Act")
                .join("Disc_ One")
                .join("3-100 - Long Player.flac")
        );
        assert_eq!(
            track_rel_path(&track, StreamCodec::Aac),
            PathBuf::from("Solo_ Act")
                .join("Disc_ One")
                .join("100 - Long Player.m4a")
        );

        let nine = Track {
            title: "Nine".into(),
            track_number: Some(9),
            ..Track::default()
        };
        assert_eq!(
            track_rel_path(&nine, StreamCodec::Flac),
            PathBuf::from("Unknown Artist")
                .join("Unknown Album")
                .join("09 - Nine.flac")
        );

        // Reserved device names are neutralised in every component.
        let reserved = Track {
            title: "CON".into(),
            artists: vec![ArtistRef {
                id: None,
                name: "NUL".into(),
            }],
            album: Some(Album {
                title: "com1.txt".into(),
                ..Album::default()
            }),
            track_number: Some(1),
            ..Track::default()
        };
        assert_eq!(
            track_rel_path(&reserved, StreamCodec::Flac),
            PathBuf::from("_NUL")
                .join("_com1.txt")
                .join("01 - _CON.flac")
        );
    }

    #[test]
    fn unique_target_path_appends_track_id_suffix_on_collision() {
        let root = Path::new(r"C:\Music\Tidal");
        let folder = root.join("Artist").join("Album");
        let rel = PathBuf::from("Artist")
            .join("Album")
            .join("01 - Title.flac");
        let base = root.join(&rel);

        assert_eq!(
            unique_target_path(root, &rel, 123, |_| false),
            base,
            "free path is returned unchanged"
        );

        let mut taken = BTreeSet::new();
        taken.insert(base.clone());
        let first = unique_target_path(root, &rel, 123, |p| taken.contains(p));
        assert_eq!(first, folder.join("01 - Title (123).flac"));
        taken.insert(first.clone());

        let second = unique_target_path(root, &rel, 123, |p| taken.contains(p));
        assert_eq!(second, folder.join("01 - Title (123-2).flac"));
        taken.insert(second.clone());

        let third = unique_target_path(root, &rel, 123, |p| taken.contains(p));
        assert_eq!(third, folder.join("01 - Title (123-3).flac"));
        assert_eq!(third.parent(), Some(folder.as_path()));
        assert_eq!(third.file_name().unwrap(), "01 - Title (123-3).flac");

        // Only the final extension is kept after the inserted suffix.
        let multi_dot = PathBuf::from("song.live.flac");
        let multi_dot_base = root.join(&multi_dot);
        assert_eq!(
            unique_target_path(root, &multi_dot, 9, |p| p == multi_dot_base),
            root.join("song.live (9).flac")
        );

        // Top-level relative file (no parent folder) also works.
        let plain = PathBuf::from("track.flac");
        assert_eq!(
            unique_target_path(root, &plain, 4, |p| p == root.join(&plain)),
            root.join("track (4).flac")
        );
    }

    #[test]
    fn unique_target_path_handles_missing_extension_and_bounded_collisions() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let rel = PathBuf::from("01 - NoExt");
        let base = root.join(&rel);
        std::fs::write(&base, b"a").unwrap();

        let first = unique_target_path(root, &rel, 77, |p| p.exists());
        assert_eq!(first, root.join("01 - NoExt (77)"));
        std::fs::write(&first, b"b").unwrap();

        let second = unique_target_path(root, &rel, 77, |p| p.exists());
        assert_eq!(second, root.join("01 - NoExt (77-2)"));
        assert!(!second.exists());

        // A closure that always reports a collision still terminates at the cap.
        let capped = unique_target_path(root, &rel, 77, |_| true);
        assert_eq!(
            capped,
            root.join(format!("01 - NoExt (77-{MAX_COLLISION_ATTEMPTS})"))
        );

        // A relative path without a file name cannot take a suffix; return the base.
        let empty_rel = unique_target_path(root, Path::new(""), 5, |_| true);
        assert_eq!(empty_rel, root.join(""));
    }

    #[test]
    fn part_path_appends_part_extension() {
        let target = Path::new(r"C:\Music\Tidal\Artist\Album\01 - Title.flac");
        assert_eq!(
            part_path(target),
            PathBuf::from(r"C:\Music\Tidal\Artist\Album\01 - Title.flac.part")
        );
        assert_eq!(
            part_path(Path::new("song.m4a")),
            PathBuf::from("song.m4a.part")
        );
        assert_eq!(part_path(Path::new("song")), PathBuf::from("song.part"));
        assert_eq!(
            part_path(&part_path(Path::new("song.flac"))),
            PathBuf::from("song.flac.part.part")
        );
        assert_eq!(part_path(target).parent(), target.parent());
        assert_eq!(
            part_path(target).file_name().unwrap(),
            "01 - Title.flac.part"
        );

        #[cfg(windows)]
        {
            use std::os::windows::ffi::{OsStrExt, OsStringExt};
            // Lone surrogate: valid Windows OsString, not valid UTF-8.
            let raw: Vec<u16> = "song.flac"
                .encode_utf16()
                .chain(std::iter::once(0xD800))
                .collect();
            let odd = PathBuf::from(OsString::from_wide(&raw));
            let part = part_path(&odd);
            let mut expected = raw.clone();
            expected.extend(".part".encode_utf16());
            let wide: Vec<u16> = part.as_os_str().encode_wide().collect();
            assert_eq!(wide, expected);
        }
    }

    #[test]
    fn cleanup_orphan_parts_removes_index_and_root_parts_only() {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path();
        let root_a = base.join("root-a");
        let root_b = base.join("root-b");
        let current = base.join("current");

        let mut index = DownloadIndex::default();
        let entry_a = entry(1, &root_a, "Artist/Album/01 - A.flac");
        let entry_b = entry(2, &root_b, "Other/02 - B.m4a");
        let entry_raw = entry(4, &root_a, "Artist/Album/raw");
        let entry_missing = entry(3, &base.join("missing-root"), "Ghost/03 - C.flac");
        write_file(&entry_a.absolute_path(), b"audio-a");
        write_file(&entry_b.absolute_path(), b"audio-b");
        for e in [&entry_a, &entry_b, &entry_raw, &entry_missing] {
            index.insert(e.clone());
        }

        // Indexed entries' own `.part` files (including a no-extension name).
        let part_a = part_path(&entry_a.absolute_path());
        let part_b = part_path(&entry_b.absolute_path());
        let part_raw = part_path(&entry_raw.absolute_path());
        write_file(&part_a, b"partial-a");
        write_file(&part_b, b"partial-b");
        write_file(&part_raw, b"partial-raw");

        // Orphan parts found by walking the entry roots.
        let root_a_stale_flac = root_a.join("Artist").join("Album").join("stale.flac.part");
        let root_a_stale_m4a = root_a.join("Artist").join("stale.m4a.part");
        let root_a_upper = root_a.join("UPPER.FLAC.PART");
        let root_b_stale = root_b.join("stale.flac.part");
        for path in [
            &root_a_stale_flac,
            &root_a_stale_m4a,
            &root_a_upper,
            &root_b_stale,
        ] {
            write_file(path, b"orphan");
        }

        // Unrelated files under the roots must stay untouched.
        let kept_root_a = [
            root_a.join("Artist").join("keep.wav.part"),
            root_a.join("notes.part"),
            root_a.join("keep.txt"),
            root_a.join("Artist").join("Album").join("other.part"),
            root_a.join("Artist").join("Album").join("raw2.part"),
            entry_a.absolute_path(),
            entry_raw.absolute_path(),
        ];
        let kept_root_b = [root_b.join("keep.m4a"), entry_b.absolute_path()];
        for path in kept_root_a.iter().chain(kept_root_b.iter()) {
            write_file(path, b"keep");
        }

        // Orphan parts and unrelated files under `current_dir`.
        let cur_top = current.join("download.flac.part");
        let cur_deep = current.join("nested").join("deeper").join("song.m4a.part");
        write_file(&cur_top, b"orphan");
        write_file(&cur_deep, b"orphan");

        let kept_current = [
            current.join("nested").join("clip.wav.part"),
            current.join("notes.part"),
            current.join("download.flac.part.bak"),
            current.join("nested").join("final.m4a"),
            current.join("nested").join("final.flac"),
        ];
        for path in &kept_current {
            write_file(path, b"keep");
        }
        // A directory named like a part file must never be deleted as a file.
        let dir_like = current.join("folder.flac.part");
        std::fs::create_dir_all(&dir_like).unwrap();
        let inside_dir = dir_like.join("inside.txt");
        std::fs::write(&inside_dir, b"keep").unwrap();

        let mut expected = vec![
            part_a.clone(),
            part_b.clone(),
            part_raw.clone(),
            root_a_stale_flac.clone(),
            root_a_stale_m4a.clone(),
            root_a_upper.clone(),
            root_b_stale.clone(),
            cur_top.clone(),
            cur_deep.clone(),
        ];
        expected.sort();

        let removed = cleanup_orphan_parts(&index, &current);
        assert_eq!(removed, expected);

        for path in &removed {
            assert!(!path.exists(), "{} must be removed", path.display());
        }
        for path in kept_root_a
            .iter()
            .chain(kept_root_b.iter())
            .chain(kept_current.iter())
        {
            assert!(path.is_file(), "{} must be kept", path.display());
        }
        assert!(dir_like.is_dir());
        assert!(inside_dir.is_file());
    }

    #[test]
    fn cleanup_orphan_parts_ignores_missing_dirs_and_directories_named_like_parts() {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path();
        let missing_current = base.join("does-not-exist");
        let mut index = DownloadIndex::default();
        index.insert(entry(9, &base.join("absent-root"), "A/B/09 - Ghost.flac"));
        assert!(cleanup_orphan_parts(&index, &missing_current).is_empty());

        let current = base.join("current");
        let dir_like = current.join("folder.flac.part");
        std::fs::create_dir_all(&dir_like).unwrap();
        let nested_keep = dir_like.join("notes.txt");
        std::fs::write(&nested_keep, b"keep").unwrap();
        let real_part = current.join("real.flac.part");
        std::fs::write(&real_part, b"part").unwrap();

        let removed = cleanup_orphan_parts(&index, &current);
        assert_eq!(removed, vec![real_part.clone()]);
        assert!(!real_part.exists());
        assert!(dir_like.is_dir());
        assert!(nested_keep.is_file());
    }

    #[test]
    fn index_roundtrip_and_missing_file_prune() {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path();
        let root_a = base.join("music-a");
        let root_b = base.join("music-b");

        let mut index = DownloadIndex::default();
        let mut e1 = entry(101, &root_a, "Artist/Album/01 - One.flac");
        e1.codec = StreamCodec::Flac;
        e1.bit_depth = Some(24);
        e1.sample_rate = Some(96_000);
        let mut e2 = entry(202, &root_b, "Other/02 - Two.m4a");
        e2.codec = StreamCodec::Aac;
        e2.bit_depth = None;
        e2.sample_rate = None;
        e2.album_id = None;
        e2.cover = None;
        let e3 = entry(303, &root_a, "Artist/Album/03 - Missing.flac");
        write_file(&e1.absolute_path(), b"one");
        write_file(&e2.absolute_path(), b"two");
        for e in [&e1, &e2, &e3] {
            index.insert(e.clone());
        }

        assert_eq!(index.get(101), Some(&e1));
        assert_eq!(index.get(202), Some(&e2));
        assert_eq!(index.get(999), None);

        // Inserting an existing id replaces the entry.
        let mut replacement = e1.clone();
        replacement.title = "Replaced".into();
        index.insert(replacement.clone());
        assert_eq!(index.get(101), Some(&replacement));
        assert_eq!(index.entries.len(), 3);
        index.insert(e1.clone());

        // Remove returns the entry and deletes only that key.
        let removed = index.remove(202).expect("entry removed");
        assert_eq!(removed, e2);
        assert!(index.get(202).is_none());
        assert_eq!(index.remove(202), None);
        assert_eq!(index.entries.len(), 2);
        index.insert(e2.clone());

        // Save creates missing parents, writes pretty JSON + newline, no temp file.
        let config_dir = base.join("nested").join("config");
        let index_path = config_dir.join("downloads.json");
        index.save(&index_path).unwrap();
        assert!(index_path.is_file());
        assert!(!config_dir.join("downloads.json.tmp").exists());
        let text = std::fs::read_to_string(&index_path).unwrap();
        assert_eq!(
            text,
            format!("{}\n", serde_json::to_string_pretty(&index).unwrap())
        );
        assert!(text.contains("\n  \"entries\": {"));
        assert!(text.contains("\"codec\": \"flac\""));
        assert!(text.contains("\"codec\": \"aac\""));

        // Load roundtrips every field without creating quarantine files.
        let loaded = DownloadIndex::load(&index_path);
        assert_eq!(loaded.entries, index.entries);
        assert_eq!(loaded.get(101), Some(&e1));
        assert_eq!(loaded.get(202), Some(&e2));
        assert_eq!(loaded.get(303), Some(&e3));
        assert!(!config_dir.join("downloads.json.corrupt").exists());

        // prune_missing removes only entries whose file no longer exists.
        let mut missing = loaded;
        let pruned = missing.prune_missing();
        assert_eq!(pruned, vec![303]);
        assert_eq!(
            missing.entries.keys().copied().collect::<Vec<_>>(),
            vec![101, 202]
        );
        assert_eq!(missing.prune_missing(), Vec::<u64>::new());
        assert!(missing.get(101).is_some());
        assert!(missing.get(202).is_some());

        // A directory at the entry path is not a downloaded file: pruned too.
        std::fs::remove_file(e2.absolute_path()).unwrap();
        std::fs::create_dir_all(e2.absolute_path()).unwrap();
        assert_eq!(missing.prune_missing(), vec![202]);
    }

    #[test]
    fn index_handles_empty_missing_and_pretty_json() {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path();
        let missing_dir = base.join("nope");
        let missing_path = missing_dir.join("downloads.json");
        let loaded = DownloadIndex::load(&missing_path);
        assert!(loaded.entries.is_empty());
        assert!(!missing_path.exists());
        assert!(!missing_dir.join("downloads.json.corrupt").exists());

        // Saving an empty index roundtrips as valid pretty JSON.
        let path = base.join("empty").join("downloads.json");
        let empty = DownloadIndex::default();
        empty.save(&path).unwrap();
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "{\n  \"entries\": {}\n}\n"
        );
        let reloaded = DownloadIndex::load(&path);
        assert!(reloaded.entries.is_empty());
        assert!(!path.with_file_name("downloads.json.corrupt").exists());

        // `#[serde(default)]`: an object without `entries` is a valid empty index.
        let obj_path = base.join("obj.json");
        std::fs::write(&obj_path, b"{}").unwrap();
        let loaded = DownloadIndex::load(&obj_path);
        assert!(loaded.entries.is_empty());
        assert!(obj_path.is_file());
        assert!(!base.join("obj.json.corrupt").exists());
    }

    #[test]
    fn corrupt_index_is_quarantined_and_empty() {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path();
        let index_dir = base.join("config");
        std::fs::create_dir_all(&index_dir).unwrap();
        let index_path = index_dir.join("downloads.json");
        let corrupt_path = index_dir.join("downloads.json.corrupt");

        // Existing downloaded files must never be touched by index recovery.
        let root = base.join("music");
        let e = entry(1, &root, "Artist/Album/01 - One.flac");
        write_file(&e.absolute_path(), b"precious audio");

        let garbage = b"{not json at all";
        std::fs::write(&index_path, garbage).unwrap();
        let loaded = DownloadIndex::load(&index_path);
        assert!(loaded.entries.is_empty());
        assert!(!index_path.exists());
        assert_eq!(std::fs::read(&corrupt_path).unwrap(), garbage);
        assert_eq!(std::fs::read(e.absolute_path()).unwrap(), b"precious audio");

        // A second corruption overwrites the previous quarantine file.
        let garbage2 = b"{\"entries\":[1,2,3]}";
        std::fs::write(&index_path, garbage2).unwrap();
        let loaded = DownloadIndex::load(&index_path);
        assert!(loaded.entries.is_empty());
        assert!(!index_path.exists());
        assert_eq!(std::fs::read(&corrupt_path).unwrap(), garbage2);
        assert_eq!(std::fs::read(e.absolute_path()).unwrap(), b"precious audio");
    }

    #[test]
    fn corrupt_index_wrong_types_and_truncated_are_quarantined() {
        let dir = tempfile::tempdir().unwrap();
        let index_path = dir.path().join("downloads.json");
        let corrupt_path = dir.path().join("downloads.json.corrupt");
        let valid_entry = r#"{"track_id":1,"root":"C:/Music","rel_path":"a.flac","title":"T","artists":"A","album":"B","album_id":null,"cover":null,"duration":1,"codec":"flac","bit_depth":null,"sample_rate":null,"bytes":1,"downloaded_at":"2026-01-01T00:00:00Z"}"#;
        let wrong_root = format!(
            "{{\"entries\":{{\"1\":{}}}}}",
            valid_entry.replace("\"C:/Music\"", "42")
        );
        let unknown_codec = format!(
            "{{\"entries\":{{\"1\":{}}}}}",
            valid_entry.replace("\"codec\":\"flac\"", "\"codec\":\"mp3\"")
        );
        let cases: Vec<(&str, String)> = vec![
            ("empty file", String::new()),
            ("truncated", format!("{{\"entries\":{{\"1\":{valid_entry}")),
            ("wrong root type", wrong_root),
            ("unknown codec", unknown_codec),
            (
                "missing field",
                r#"{"entries":{"1":{"track_id":1,"root":"C:/Music"}}}"#.to_owned(),
            ),
            ("entries array", r#"{"entries":[]}"#.to_owned()),
            (
                "negative track key",
                format!("{{\"entries\":{{\"-1\":{valid_entry}}}}}"),
            ),
        ];
        for (label, payload) in cases {
            std::fs::write(&index_path, &payload).unwrap();
            let loaded = DownloadIndex::load(&index_path);
            assert!(loaded.entries.is_empty(), "{label}: must load as empty");
            assert!(
                !index_path.exists(),
                "{label}: corrupt file must be moved aside"
            );
            assert_eq!(
                std::fs::read_to_string(&corrupt_path).unwrap(),
                payload,
                "{label}: quarantine keeps the original bytes"
            );
        }
    }

    #[test]
    fn entry_resolves_against_its_own_root_not_current_dir() {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path();
        let root_a = base.join("drive-a").join("Music");
        let root_b = base.join("drive-b").join("Music");
        let rel = PathBuf::from("Artist")
            .join("Album")
            .join("01 - Same Song.flac");

        let a = entry(1, &root_a, &rel);
        let b = entry(2, &root_b, &rel);
        write_file(&a.absolute_path(), b"a");
        write_file(&b.absolute_path(), b"b");

        let mut index = DownloadIndex::default();
        index.insert(a.clone());
        index.insert(b.clone());

        let path_a = index.get(1).unwrap().absolute_path();
        let path_b = index.get(2).unwrap().absolute_path();
        assert_eq!(path_a, root_a.join(&rel));
        assert_eq!(path_b, root_b.join(&rel));
        assert_ne!(path_a, path_b);
        assert!(path_a.is_file());
        assert!(path_b.is_file());
        assert!(path_a.starts_with(&root_a));
        assert!(path_b.starts_with(&root_b));

        // Both entries survive pruning: each resolves under its own root.
        let mut pruned = index.clone();
        assert!(pruned.prune_missing().is_empty());
        assert_eq!(
            pruned.get(1).map(DownloadEntry::absolute_path),
            Some(path_a.clone())
        );
        assert_eq!(
            pruned.get(2).map(DownloadEntry::absolute_path),
            Some(path_b.clone())
        );

        // Removing the file under root_b only prunes entry 2.
        std::fs::remove_file(b.absolute_path()).unwrap();
        assert_eq!(pruned.prune_missing(), vec![2]);
        assert_eq!(
            pruned.get(1).map(DownloadEntry::absolute_path),
            Some(path_a)
        );
        assert!(pruned.get(2).is_none());

        // A relative root resolves lexically against that root, never the CWD.
        let relative = entry(
            3,
            Path::new("relative-root"),
            PathBuf::from("Artist").join("Album").join("03 - Rel.flac"),
        );
        assert_eq!(
            relative.absolute_path(),
            Path::new("relative-root")
                .join("Artist")
                .join("Album")
                .join("03 - Rel.flac")
        );
    }

    #[test]
    fn build_tag_contains_expected_metadata_and_cover() {
        let track = sample_track();
        let cover = vec![0xFF, 0xD8, 0xFF, 0xE0, 0x00, 0x10, 0x4A, 0x46];
        let tag = build_tag(&track, Some(&cover));

        assert_eq!(tag.tag_type(), TagType::VorbisComments);
        assert_eq!(tag.get_string(ItemKey::TrackTitle), Some("Instant Crush"));
        assert_eq!(
            tag.get_string(ItemKey::TrackArtist),
            Some("Daft Punk, Julian Casablancas")
        );
        assert_eq!(
            tag.get_string(ItemKey::AlbumTitle),
            Some("Random Access Memories")
        );
        assert_eq!(tag.get_string(ItemKey::AlbumArtist), Some("Daft Punk"));
        assert_eq!(tag.get_string(ItemKey::TrackNumber), Some("5"));
        assert_eq!(tag.get_string(ItemKey::DiscNumber), Some("1"));
        assert_eq!(tag.get_string(ItemKey::Year), Some("2013"));

        assert_eq!(tag.title().as_deref(), Some("Instant Crush"));
        assert_eq!(
            tag.artist().as_deref(),
            Some("Daft Punk, Julian Casablancas")
        );
        assert_eq!(tag.album().as_deref(), Some("Random Access Memories"));
        assert_eq!(tag.track(), Some(5));
        assert_eq!(tag.disk(), Some(1));

        assert_eq!(tag.pictures().len(), 1);
        let picture = &tag.pictures()[0];
        assert_eq!(picture.pic_type(), PictureType::CoverFront);
        assert_eq!(picture.mime_type(), Some(&MimeType::Jpeg));
        assert_eq!(picture.mime_type().map(|m| m.as_str()), Some("image/jpeg"));
        assert_eq!(picture.data(), cover.as_slice());

        assert!(build_tag(&track, None).pictures().is_empty());
        assert!(build_tag(&track, Some(&[])).pictures().is_empty());
    }

    #[test]
    fn build_tag_omits_missing_metadata_and_uses_artist_fallback() {
        let track = Track {
            id: 7,
            title: String::new(),
            artist: Some(ArtistRef {
                id: None,
                name: "Solo Artist".into(),
            }),
            album: Some(Album {
                title: String::new(),
                release_date: Some("not-a-date".into()),
                ..Album::default()
            }),
            ..Track::default()
        };
        let tag = build_tag(&track, None);
        assert_eq!(tag.get_string(ItemKey::TrackArtist), Some("Solo Artist"));
        assert_eq!(tag.get_string(ItemKey::AlbumArtist), Some("Solo Artist"));
        assert!(tag.get_string(ItemKey::TrackTitle).is_none());
        assert!(tag.get_string(ItemKey::AlbumTitle).is_none());
        assert!(tag.get_string(ItemKey::TrackNumber).is_none());
        assert!(tag.get_string(ItemKey::DiscNumber).is_none());
        assert!(tag.get_string(ItemKey::Year).is_none());
        assert!(tag.pictures().is_empty());

        for good in ["2013-05-17", "2013", " 2013 ", "2013-"] {
            let mut t = track.clone();
            t.album.as_mut().unwrap().release_date = Some(good.into());
            assert_eq!(
                build_tag(&t, None).get_string(ItemKey::Year),
                Some("2013"),
                "date {good:?}"
            );
        }
        for bad in ["", "202", "20245-01-01", "abcd-05-17", "20x3-01-01"] {
            let mut t = track.clone();
            t.album.as_mut().unwrap().release_date = Some(bad.into());
            assert_eq!(
                build_tag(&t, None).get_string(ItemKey::Year),
                None,
                "date {bad:?}"
            );
        }
    }

    #[test]
    fn write_tags_roundtrips_on_generated_flac() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("05 - Instant Crush.flac");
        write_minimal_flac(&path);

        let track = sample_track();
        let cover = vec![0xFF, 0xD8, 0xFF, 0xE0, 1, 2, 3, 4];
        write_tags(&path, &track, Some(&cover)).unwrap();

        let tagged = lofty::read_from_path(&path).unwrap();
        assert_eq!(tagged.file_type(), lofty::file::FileType::Flac);
        let tag = tagged.primary_tag().expect("Vorbis comments tag written");
        assert_eq!(tag.tag_type(), TagType::VorbisComments);
        assert_eq!(tag.get_string(ItemKey::TrackTitle), Some("Instant Crush"));
        assert_eq!(
            tag.get_string(ItemKey::TrackArtist),
            Some("Daft Punk, Julian Casablancas")
        );
        assert_eq!(
            tag.get_string(ItemKey::AlbumTitle),
            Some("Random Access Memories")
        );
        assert_eq!(tag.get_string(ItemKey::AlbumArtist), Some("Daft Punk"));
        assert_eq!(tag.get_string(ItemKey::TrackNumber), Some("5"));
        assert_eq!(tag.get_string(ItemKey::DiscNumber), Some("1"));
        assert_eq!(tag.get_string(ItemKey::Year), Some("2013"));

        let picture = tag.pictures().first().expect("embedded front cover");
        assert_eq!(picture.pic_type(), PictureType::CoverFront);
        assert_eq!(picture.mime_type(), Some(&MimeType::Jpeg));
        assert_eq!(picture.data(), cover.as_slice());

        // Container marker and trailing (audio) bytes survived the rewrite.
        let bytes = std::fs::read(&path).unwrap();
        assert!(bytes.starts_with(b"fLaC"));
        assert!(bytes.ends_with(b"FAKEAUDIO"));
    }

    #[test]
    fn write_tags_preserves_unrelated_metadata_and_replaces_track_fields() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("song.flac");
        write_minimal_flac(&path);

        // Seed an unrelated comment as an existing tag item.
        let mut seed = Tag::new(TagType::VorbisComments);
        seed.insert_text(ItemKey::Comment, "keep me".into());
        seed.save_to_path(&path, WriteOptions::default()).unwrap();

        let cover1 = vec![0xFF, 0xD8, 0xFF, 0xE0, 1, 1, 1, 1];
        let mut first = sample_track();
        first.title = "First Title".into();
        write_tags(&path, &first, Some(&cover1)).unwrap();

        let mut second = sample_track();
        second.title = "Second Title".into();
        second.artists = vec![ArtistRef {
            id: Some(9),
            name: "Other Artist".into(),
        }];
        second.album = Some(Album {
            title: "Other Album".into(),
            release_date: Some("2020-01-02".into()),
            ..Album::default()
        });
        second.track_number = Some(9);
        second.disc_number = Some(2);
        let cover2 = vec![0xFF, 0xD8, 0xFF, 0xE0, 2, 2, 2, 2];
        write_tags(&path, &second, Some(&cover2)).unwrap();

        let tagged = read_flac(&path);
        let tag = tagged.primary_tag().unwrap();
        assert_eq!(tag.get_string(ItemKey::Comment), Some("keep me"));
        assert_eq!(tag.get_string(ItemKey::TrackTitle), Some("Second Title"));
        assert_eq!(tag.get_string(ItemKey::TrackArtist), Some("Other Artist"));
        assert_eq!(tag.get_string(ItemKey::AlbumTitle), Some("Other Album"));
        assert_eq!(tag.get_string(ItemKey::AlbumArtist), Some("Other Artist"));
        assert_eq!(tag.get_string(ItemKey::TrackNumber), Some("9"));
        assert_eq!(tag.get_string(ItemKey::DiscNumber), Some("2"));
        assert_eq!(tag.get_string(ItemKey::Year), Some("2020"));
        assert_eq!(tag.pictures().len(), 1);
        assert_eq!(tag.pictures()[0].data(), cover2.as_slice());
        for key in [
            ItemKey::TrackTitle,
            ItemKey::TrackArtist,
            ItemKey::AlbumTitle,
            ItemKey::AlbumArtist,
            ItemKey::Year,
        ] {
            assert_eq!(
                tag.get_items(key).count(),
                1,
                "no duplicate items for {key:?}"
            );
        }

        // Writing without a cover keeps the cover already embedded.
        write_tags(&path, &second, None).unwrap();
        let tagged = read_flac(&path);
        let tag = tagged.primary_tag().unwrap();
        assert_eq!(tag.pictures().len(), 1);
        assert_eq!(tag.pictures()[0].data(), cover2.as_slice());
    }

    #[test]
    fn write_tags_works_on_part_file_and_reports_errors() {
        let dir = tempfile::tempdir().unwrap();
        let part = dir.path().join("05 - Instant Crush.flac.part");
        write_minimal_flac(&part);

        // `.part` has no audio extension: format detection must use content.
        write_tags(&part, &sample_track(), None).unwrap();
        let tagged = read_flac(&part);
        let tag = tagged.primary_tag().unwrap();
        assert_eq!(tag.get_string(ItemKey::TrackTitle), Some("Instant Crush"));
        assert_eq!(
            tag.get_string(ItemKey::TrackArtist),
            Some("Daft Punk, Julian Casablancas")
        );
        assert!(tag.pictures().is_empty());
        assert!(std::fs::read(&part).unwrap().starts_with(b"fLaC"));

        let missing = dir.path().join("missing.flac");
        let err = write_tags(&missing, &sample_track(), None).unwrap_err();
        assert!(
            err.to_string().contains("missing.flac"),
            "error context should mention the path: {err}"
        );

        let garbage = dir.path().join("garbage.flac");
        std::fs::write(&garbage, b"not an audio file at all").unwrap();
        assert!(write_tags(&garbage, &sample_track(), None).is_err());
        assert_eq!(
            std::fs::read(&garbage).unwrap(),
            b"not an audio file at all"
        );

        let garbage_part = dir.path().join("garbage.flac.part");
        std::fs::write(&garbage_part, b"still not audio").unwrap();
        assert!(write_tags(&garbage_part, &sample_track(), None).is_err());
    }
}
