//! LRC parsing and plain-lyrics fallback for the right-panel lyrics view.
//!
//! Pure, network-free helpers: the App requests `ApiRequest::Lyrics` and feeds
//! the resulting [`crate::api::LyricsResponse`] through [`parse_lyrics`].

use crate::api::LyricsResponse;

/// One displayable lyric line. `time_secs` is `Some` for timed LRC lines.
#[derive(Clone, Debug, PartialEq)]
pub struct LyricLine {
    pub time_secs: Option<f64>,
    pub text: String,
}

/// Parsed lyrics ready for rendering: synced timed lines plus an optional
/// plain-text fallback (from the plain lyrics field or stripped subtitles).
#[derive(Clone, Debug, PartialEq, Default)]
pub struct ParsedLyrics {
    pub synced: Vec<LyricLine>,
    pub plain: Option<String>,
}

/// Parses one LRC timestamp body (`mm:ss`, `mm:ss.x`, `mm:ss.xx`,
/// `mm:ss.xxx`; minutes may have multiple digits, seconds are 1-2 digits below
/// 60). Returns `None` for metadata and malformed tags.
fn parse_timestamp(raw: &str) -> Option<f64> {
    let inner = raw.trim();
    let (minutes_text, rest) = inner.split_once(':')?;
    if minutes_text.is_empty() || !minutes_text.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let minutes: f64 = minutes_text.parse().ok()?;
    let (seconds_text, fraction_text) = match rest.split_once('.') {
        Some((seconds, fraction)) => (seconds, Some(fraction)),
        None => (rest, None),
    };
    if seconds_text.is_empty()
        || seconds_text.len() > 2
        || !seconds_text.bytes().all(|b| b.is_ascii_digit())
    {
        return None;
    }
    let seconds: u32 = seconds_text.parse().ok()?;
    if seconds >= 60 {
        return None;
    }
    let fraction = match fraction_text {
        Some(fraction) => {
            if fraction.is_empty()
                || fraction.len() > 3
                || !fraction.bytes().all(|b| b.is_ascii_digit())
            {
                return None;
            }
            let value: f64 = fraction.parse().ok()?;
            value / 10f64.powi(fraction.len() as i32)
        }
        None => 0.0,
    };
    let total = minutes * 60.0 + seconds as f64 + fraction;
    total.is_finite().then_some(total)
}

/// Recognized LRC metadata keys (`[ar:...]`, `[ti:...]`, `[offset:...]`, ...).
/// Unknown bracketed groups such as `[Oh-oh]` or `[xx:bad]` are lyric text and
/// must be preserved both when parsing synced lines and when stripping.
fn is_recognized_metadata_tag(inner: &str) -> bool {
    const KEYS: [&str; 15] = [
        "ti", "ar", "al", "au", "lr", "length", "by", "offset", "re", "ve", "tool", "encoding",
        "lang", "la", "id",
    ];
    let trimmed = inner.trim();
    let Some((key, _value)) = trimmed.split_once(':') else {
        return false;
    };
    let key = key.trim();
    !key.is_empty()
        && key.len() <= 16
        && key.bytes().all(|b| b.is_ascii_alphabetic())
        && KEYS.iter().any(|known| key.eq_ignore_ascii_case(known))
}

/// Splits leading timestamp/metadata groups from an LRC line. Only valid
/// timestamps and recognized metadata tags are consumed; the first unknown
/// bracketed group (e.g. `[Oh-oh]`) and everything after it stay as lyric text.
fn split_leading_tags(line: &str) -> (Vec<&str>, &str) {
    let mut stamps = Vec::new();
    let mut rest = line.trim_start();
    while let Some(after_open) = rest.strip_prefix('[') {
        let Some(end) = after_open.find(']') else {
            break;
        };
        let inner = &after_open[..end];
        if parse_timestamp(inner).is_some() {
            stamps.push(inner);
        } else if !is_recognized_metadata_tag(inner) {
            break;
        }
        rest = after_open[end + 1..].trim_start();
    }
    (stamps, rest)
}

/// Parses LRC text into timed lines sorted by timestamp (stable).
pub fn parse_lrc(lrc: &str) -> Vec<LyricLine> {
    let mut lines = Vec::new();
    for line in lrc.lines() {
        let (tags, text) = split_leading_tags(line);
        let text = text.trim();
        if text.is_empty() {
            continue;
        }
        for stamp in tags.iter().filter_map(|tag| parse_timestamp(tag)) {
            lines.push(LyricLine {
                time_secs: Some(stamp),
                text: text.to_owned(),
            });
        }
    }
    // Stable sort keeps original order for equal timestamps.
    lines.sort_by(|a, b| {
        a.time_secs
            .unwrap_or(0.0)
            .partial_cmp(&b.time_secs.unwrap_or(0.0))
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    lines
}

/// Builds [`ParsedLyrics`] from the API response: synced lines come from
/// `subtitles`; plain text prefers `lyrics`, falling back to timestamps
/// stripped out of `subtitles`.
pub fn parse_lyrics(resp: &LyricsResponse) -> ParsedLyrics {
    let synced = resp.subtitles.as_deref().map(parse_lrc).unwrap_or_default();
    let plain_from_lyrics = resp
        .lyrics
        .as_deref()
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .map(|text| text.replace("\r\n", "\n"));
    let plain = plain_from_lyrics.or_else(|| {
        let stripped = resp
            .subtitles
            .as_deref()
            .map(strip_lrc_timestamps)
            .unwrap_or_default();
        (!stripped.is_empty()).then_some(stripped)
    });
    ParsedLyrics { synced, plain }
}

/// Returns the index of the last timed line whose timestamp is `<= pos_secs`.
/// `None` for an empty/untimed list, `NaN`, or positions before the first
/// timed line.
pub fn active_line(synced: &[LyricLine], pos_secs: f64) -> Option<usize> {
    if pos_secs.is_nan() {
        return None;
    }
    let mut active = None;
    for (index, line) in synced.iter().enumerate() {
        if let Some(time) = line.time_secs
            && time.is_finite()
            && time <= pos_secs
        {
            active = Some(index);
        }
    }
    active
}

/// Removes LRC timestamps and metadata tags while preserving line structure.
pub fn strip_lrc_timestamps(text: &str) -> String {
    let mut lines = Vec::new();
    for line in text.lines() {
        let mut cleaned = String::with_capacity(line.len());
        let mut rest = line;
        while let Some(start) = rest.find('[') {
            cleaned.push_str(&rest[..start]);
            let after_open = &rest[start + 1..];
            match after_open.find(']') {
                Some(end) => {
                    let inner = &after_open[..end];
                    if parse_timestamp(inner).is_none() && !is_recognized_metadata_tag(inner) {
                        cleaned.push('[');
                        cleaned.push_str(inner);
                        cleaned.push(']');
                    }
                    rest = &after_open[end + 1..];
                }
                None => {
                    cleaned.push_str(&rest[start..]);
                    rest = "";
                    break;
                }
            }
        }
        cleaned.push_str(rest);
        let cleaned = cleaned.trim();
        if !cleaned.is_empty() {
            lines.push(cleaned.to_owned());
        }
    }
    lines.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn timed(secs: f64, text: &str) -> LyricLine {
        LyricLine {
            time_secs: Some(secs),
            text: text.to_owned(),
        }
    }

    #[test]
    fn parse_lrc_handles_centiseconds_milliseconds_and_multiple_timestamps() {
        let parsed = parse_lrc(
            "[00:12.34]Hello\n\
             [01:02.5]Half second\n\
             [00:01.234][00:03.50]Chorus line\n\
             [10:00]End",
        );
        assert_eq!(
            parsed,
            vec![
                timed(1.234, "Chorus line"),
                timed(3.5, "Chorus line"),
                timed(12.34, "Hello"),
                timed(62.5, "Half second"),
                timed(600.0, "End"),
            ]
        );
    }

    #[test]
    fn parse_lrc_skips_metadata_and_blanks_and_sorts() {
        let parsed = parse_lrc(
            "[ar:The Band]\r\n\
             [ti:Song Title]\r\n\
             [offset:+250]\r\n\
             [by:someone]\r\n\
             [00:20.00]Second\r\n\
             [00:10.00]First\r\n\
             [00:20.00]Second again\r\n\
             [00:15.00]   \r\n\
             [00:30.00]  keep   inner  spaces  \r\n\
             loose untimed line\r\n\
             [xx:bad]Not timed",
        );
        assert_eq!(
            parsed,
            vec![
                timed(10.0, "First"),
                timed(20.0, "Second"),
                timed(20.0, "Second again"),
                timed(30.0, "keep   inner  spaces"),
            ]
        );
    }

    #[test]
    fn strip_lrc_timestamps_for_plain_fallback() {
        let stripped = strip_lrc_timestamps(
            "[ar:Artist]\n\
             [ti:Song]\n\
             [00:01.00][00:05.20]  Hello   world  \n\
             [01:02.345]\n\
             [00:10.00]Second line\n\
             [offset:500]",
        );
        assert_eq!(stripped, "Hello   world\nSecond line");
        assert_eq!(
            strip_lrc_timestamps("[00:03] [00:04] Multiple\n[Chorus] Kept marker"),
            "Multiple\n[Chorus] Kept marker"
        );
        assert_eq!(strip_lrc_timestamps("[00:01.00]   \n[ar:X]"), "");
        assert_eq!(
            strip_lrc_timestamps("  just plain text  "),
            "just plain text"
        );
    }

    #[test]
    fn parse_lyrics_prefers_synced_and_falls_back_to_plain() {
        let both = LyricsResponse {
            lyrics: Some("  Plain A\nPlain B  ".to_owned()),
            subtitles: Some("[00:01.00]Timed".to_owned()),
        };
        let parsed = parse_lyrics(&both);
        assert_eq!(parsed.synced, vec![timed(1.0, "Timed")]);
        assert_eq!(parsed.plain.as_deref(), Some("Plain A\nPlain B"));

        let fallback = LyricsResponse {
            lyrics: None,
            subtitles: Some("[00:01.00]Timed\n[00:02.00]Next".to_owned()),
        };
        let parsed = parse_lyrics(&fallback);
        assert_eq!(parsed.synced, vec![timed(1.0, "Timed"), timed(2.0, "Next")]);
        assert_eq!(parsed.plain.as_deref(), Some("Timed\nNext"));

        let plain_only = LyricsResponse {
            lyrics: Some("Only plain".to_owned()),
            subtitles: None,
        };
        let parsed = parse_lyrics(&plain_only);
        assert!(parsed.synced.is_empty());
        assert_eq!(parsed.plain.as_deref(), Some("Only plain"));

        let whitespace_lyrics = LyricsResponse {
            lyrics: Some("   \n\t ".to_owned()),
            subtitles: None,
        };
        assert_eq!(parse_lyrics(&whitespace_lyrics), ParsedLyrics::default());

        let metadata_only_subtitles = LyricsResponse {
            lyrics: None,
            subtitles: Some("[ar:X]\n[00:01.00]   ".to_owned()),
        };
        assert_eq!(
            parse_lyrics(&metadata_only_subtitles),
            ParsedLyrics::default()
        );

        assert_eq!(
            parse_lyrics(&LyricsResponse::default()),
            ParsedLyrics::default()
        );
    }

    #[test]
    fn active_line_boundaries_and_empty() {
        assert_eq!(active_line(&[], 10.0), None);
        assert_eq!(
            active_line(
                &[LyricLine {
                    time_secs: None,
                    text: "untimed".into(),
                }],
                10.0
            ),
            None
        );

        let lines = vec![
            timed(1.0, "one"),
            timed(3.0, "three a"),
            timed(3.0, "three b"),
            timed(10.0, "ten"),
        ];
        assert_eq!(active_line(&lines, 0.99), None);
        assert_eq!(active_line(&lines, -5.0), None);
        assert_eq!(active_line(&lines, f64::NAN), None);
        assert_eq!(active_line(&lines, f64::NEG_INFINITY), None);
        assert_eq!(active_line(&lines, 1.0), Some(0));
        assert_eq!(active_line(&lines, 2.99), Some(0));
        assert_eq!(active_line(&lines, 3.0), Some(2));
        assert_eq!(active_line(&lines, 5.0), Some(2));
        assert_eq!(active_line(&lines, 10.0), Some(3));
        assert_eq!(active_line(&lines, 999.0), Some(3));
        assert_eq!(active_line(&lines, f64::INFINITY), Some(3));
    }

    #[test]
    fn parse_lrc_fraction_digits_and_malformed_tags() {
        let parsed = parse_lrc(
            "[00:01.5]One digit\n\
             [00:01.05]Two digits\n\
             [00:01.005]Three digits\n\
             [00:01.1234]Too many digits\n\
             [00:60.00]Seconds out of range\n\
             [00:05.]Trailing dot\n\
             [0:05]Short seconds\n\
             [123:00.00]Long minutes\n\
             [ 00:07.50 ]Spaced tag\n\
             [00:05:00]Extra colon\n\
             [-1:00]Negative\n\
             [00:08]No fraction",
        );
        assert_eq!(
            parsed,
            vec![
                timed(1.005, "Three digits"),
                timed(1.05, "Two digits"),
                timed(1.5, "One digit"),
                timed(5.0, "Short seconds"),
                timed(7.5, "Spaced tag"),
                timed(8.0, "No fraction"),
                timed(7380.0, "Long minutes"),
            ]
        );
    }

    #[test]
    fn parse_lrc_ignores_untimed_and_keeps_equal_time_order() {
        let parsed = parse_lrc(
            "untimed first\n\
             [00:02.00]First at two\n\
             [00:02.00]Second at two\n\
             [00:01.00]First at one\n\
             [00:02.00]Third at two",
        );
        let texts: Vec<&str> = parsed.iter().map(|line| line.text.as_str()).collect();
        assert_eq!(
            texts,
            vec![
                "First at one",
                "First at two",
                "Second at two",
                "Third at two"
            ]
        );
        assert!(parsed.iter().all(|line| line.time_secs.is_some()));
    }

    #[test]
    fn parse_lyrics_edge_inputs_and_crlf_subtitles() {
        let resp = LyricsResponse {
            lyrics: None,
            subtitles: Some("[00:01.00]A\r\n[00:02.00]B\r\n".to_owned()),
        };
        let parsed = parse_lyrics(&resp);
        assert_eq!(parsed.synced, vec![timed(1.0, "A"), timed(2.0, "B")]);
        assert_eq!(parsed.plain.as_deref(), Some("A\nB"));

        let empty_strings = LyricsResponse {
            lyrics: Some(String::new()),
            subtitles: Some(String::new()),
        };
        assert_eq!(parse_lyrics(&empty_strings), ParsedLyrics::default());

        let plain_only_whitespace_subtitles = LyricsResponse {
            lyrics: Some("  keep me  ".to_owned()),
            subtitles: Some("  \n ".to_owned()),
        };
        let parsed = parse_lyrics(&plain_only_whitespace_subtitles);
        assert!(parsed.synced.is_empty());
        assert_eq!(parsed.plain.as_deref(), Some("keep me"));
    }

    #[test]
    fn strip_lrc_timestamps_plain_and_crlf() {
        assert_eq!(
            strip_lrc_timestamps("Line one\r\nLine two\r\n"),
            "Line one\nLine two"
        );
        assert_eq!(strip_lrc_timestamps("[00:01.00]A\r\n[00:02.00]B"), "A\nB");
        assert_eq!(strip_lrc_timestamps(""), "");
        assert_eq!(strip_lrc_timestamps("[ti:Only metadata]"), "");
    }

    #[test]
    fn active_line_handles_untimed_entries() {
        let lines = vec![
            LyricLine {
                time_secs: None,
                text: "intro".into(),
            },
            timed(1.0, "one"),
            LyricLine {
                time_secs: None,
                text: "untimed".into(),
            },
            timed(5.0, "five"),
        ];
        assert_eq!(active_line(&lines, 0.5), None);
        assert_eq!(active_line(&lines, 1.0), Some(1));
        assert_eq!(active_line(&lines, 2.0), Some(1));
        assert_eq!(active_line(&lines, 5.0), Some(3));
    }

    #[test]
    fn parse_lrc_preserves_bracketed_lyrics_and_unknown_metadata_like_text() {
        let parsed = parse_lrc(
            "[ar:Artist]\r\n\
             [00:01][Oh-oh]\r\n\
             [00:02]Next\r\n\
             [00:03][00:04][Oh-oh] again\r\n\
             [00:05][xx:bad] Sung text\r\n\
             [ti:Title][00:06]After metadata\r\n\
             [Chorus] untimed\r\n\
             [foo:bar] also untimed",
        );
        assert_eq!(
            parsed,
            vec![
                timed(1.0, "[Oh-oh]"),
                timed(2.0, "Next"),
                timed(3.0, "[Oh-oh] again"),
                timed(4.0, "[Oh-oh] again"),
                timed(5.0, "[xx:bad] Sung text"),
                timed(6.0, "After metadata"),
            ]
        );

        let stripped = strip_lrc_timestamps(
            "[00:01][Oh-oh]\n\
             [00:02]Next\n\
             [xx:bad] kept\n\
             [ar:Artist]\n\
             [00:03][foo:bar] tail",
        );
        assert_eq!(stripped, "[Oh-oh]\nNext\n[xx:bad] kept\n[foo:bar] tail");

        let fallback = parse_lyrics(&LyricsResponse {
            lyrics: None,
            subtitles: Some("[00:01][Oh-oh]\n[00:02]Next".to_owned()),
        });
        assert_eq!(
            fallback.synced,
            vec![timed(1.0, "[Oh-oh]"), timed(2.0, "Next")]
        );
        assert_eq!(fallback.plain.as_deref(), Some("[Oh-oh]\nNext"));
    }
}
