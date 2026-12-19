//! Stream URL resolution via Tidal's v1 playback info endpoint.
//!
//! This endpoint stays on v1: v2 `trackManifests` only serves CENC-encrypted
//! DASH/HLS, while v1 `playbackinfopostpaywall` returns unencrypted BTS
//! manifests (raw FLAC at LOSSLESS, AAC at HIGH) that can be played directly.
//! Only a TIDAL (non-hi-res) login is supported, so the tier chain is
//! `LOSSLESS -> HIGH` or `HIGH` alone, and DASH/unknown MIME answers are
//! never decoded.

use base64::Engine as _;
use serde::Deserialize;

use crate::config::QualityPref;

use super::*;

const BTS_MIME: &str = "application/vnd.tidal.bts";

#[derive(Debug, Deserialize)]
struct BtsManifest {
    #[serde(default)]
    codecs: String,
    #[serde(rename = "encryptionType", default)]
    encryption_type: Option<String>,
    #[serde(default)]
    urls: Vec<String>,
}

#[derive(Debug, Deserialize)]
struct PlaybackInfo {
    #[serde(default)]
    manifest: String,
    #[serde(rename = "manifestMimeType", default)]
    manifest_mime_type: String,
    #[serde(rename = "bitDepth", default)]
    bit_depth: Option<i32>,
    #[serde(rename = "sampleRate", default)]
    sample_rate: Option<i32>,
}

fn decode_bts_manifest(manifest_b64: &str) -> Result<BtsManifest, ApiError> {
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(manifest_b64)
        .map_err(|err| ApiError::Transport(format!("invalid BTS manifest base64: {err}")))?;
    serde_json::from_slice(&bytes)
        .map_err(|err| ApiError::Transport(format!("invalid BTS manifest: {err}")))
}

impl ApiClient {
    /// Resolves a playable stream for `track_id`.
    ///
    /// Tries the quality tiers in preference order. A 403 means the account is
    /// not entitled to that tier, so the next tier is tried; any other error
    /// (including an unrecoverable 401 after the core refresh-and-retry)
    /// propagates. A 200 response whose MIME type or codecs do not match the
    /// requested tier is skipped, and when no tier yields a stream the result
    /// is an [`ApiError::Api`] with status 403.
    pub async fn resolve_stream(
        &self,
        track_id: u64,
        quality: QualityPref,
    ) -> Result<StreamInfo, ApiError> {
        let tiers: &[&str] = match quality {
            QualityPref::LosslessPreferred => &["LOSSLESS", "HIGH"],
            QualityPref::High => &["HIGH"],
        };
        let url = join_url(
            &self.endpoints.v1,
            &format!("/tracks/{track_id}/playbackinfopostpaywall"),
        );

        for &tier in tiers {
            // Rebuilt on every attempt (including after a 401 refresh) so the
            // retry carries the refreshed session id and country code.
            let text = match self
                .get_checked_rebuilding_query(&url, |auth| {
                    let mut params: Vec<(String, String)> = vec![
                        ("countryCode".to_owned(), auth.country_code.clone()),
                        ("audioquality".to_owned(), tier.to_owned()),
                        ("playbackmode".to_owned(), "STREAM".to_owned()),
                        ("assetpresentation".to_owned(), "FULL".to_owned()),
                        ("immersiveaudio".to_owned(), "false".to_owned()),
                    ];
                    if let Some(session_id) = &auth.session_id {
                        params.push(("sessionId".to_owned(), session_id.clone()));
                    }
                    params
                })
                .await
            {
                Ok(text) => text,
                Err(ApiError::Api { status: 403, .. }) => {
                    tracing::debug!(track_id, tier, "tier not entitled; trying next tier");
                    continue;
                }
                Err(err) => return Err(err),
            };

            let info: PlaybackInfo = parse_json(&text)?;
            if info.manifest_mime_type != BTS_MIME {
                tracing::debug!(
                    track_id,
                    tier,
                    mime = %info.manifest_mime_type,
                    "unsupported manifest MIME; skipping tier"
                );
                continue;
            }

            let manifest = decode_bts_manifest(&info.manifest)?;
            if manifest.urls.is_empty() {
                tracing::debug!(track_id, tier, "BTS manifest has no urls; skipping tier");
                continue;
            }
            let delivered = DeliveredQuality {
                bit_depth: info.bit_depth,
                sample_rate: info.sample_rate,
            };

            match tier {
                "LOSSLESS" => {
                    let unencrypted =
                        matches!(manifest.encryption_type.as_deref(), None | Some("NONE"));
                    if manifest.codecs == "flac" && unencrypted {
                        return Ok(StreamInfo {
                            urls: manifest.urls,
                            codec: StreamCodec::Flac,
                            tier: StreamTier::Lossless,
                            delivered,
                        });
                    }
                    tracing::debug!(
                        track_id,
                        tier,
                        codecs = %manifest.codecs,
                        encryption = ?manifest.encryption_type,
                        "BTS answer is not unencrypted FLAC; skipping tier"
                    );
                }
                "HIGH" => {
                    if manifest.codecs.starts_with("mp4a")
                        && let Some(first_url) = manifest.urls.into_iter().next()
                    {
                        return Ok(StreamInfo {
                            urls: vec![first_url],
                            codec: StreamCodec::Aac,
                            tier: StreamTier::High,
                            delivered,
                        });
                    }
                    tracing::debug!(
                        track_id,
                        tier,
                        codecs = %manifest.codecs,
                        "BTS answer is not AAC; skipping tier"
                    );
                }
                _ => {}
            }
        }

        Err(ApiError::Api {
            status: 403,
            message: format!("no stream available for track {track_id}"),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::test_support::*;
    use serde_json::json;
    use tokio::sync::mpsc::unbounded_channel;
    use wiremock::matchers::{basic_auth, bearer_token, method, path, query_param};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    const TRACK_PATH: &str = "/v1/tracks/123/playbackinfopostpaywall";

    fn bts_manifest(codecs: &str, encryption: Option<&str>, urls: &[&str]) -> String {
        let mut value = json!({ "codecs": codecs, "urls": urls });
        if let Some(encryption) = encryption {
            value["encryptionType"] = json!(encryption);
        }
        base64::engine::general_purpose::STANDARD.encode(value.to_string())
    }

    fn playback_info(
        manifest: &str,
        mime: &str,
        bit_depth: Option<i32>,
        sample_rate: Option<i32>,
    ) -> serde_json::Value {
        let mut value = json!({
            "manifest": manifest,
            "manifestMimeType": mime,
        });
        if let Some(bit_depth) = bit_depth {
            value["bitDepth"] = json!(bit_depth);
        }
        if let Some(sample_rate) = sample_rate {
            value["sampleRate"] = json!(sample_rate);
        }
        value
    }

    fn bts_response(
        codecs: &str,
        encryption: Option<&str>,
        urls: &[&str],
        bit_depth: Option<i32>,
        sample_rate: Option<i32>,
    ) -> ResponseTemplate {
        ResponseTemplate::new(200).set_body_json(playback_info(
            &bts_manifest(codecs, encryption, urls),
            "application/vnd.tidal.bts",
            bit_depth,
            sample_rate,
        ))
    }

    async fn mount_tier(server: &MockServer, quality: &str, response: ResponseTemplate) {
        Mock::given(method("GET"))
            .and(path(TRACK_PATH))
            .and(bearer_token("test-token"))
            .and(query_param("countryCode", "US"))
            .and(query_param("audioquality", quality))
            .respond_with(response)
            .expect(1)
            .mount(server)
            .await;
    }

    fn forbidden() -> ResponseTemplate {
        ResponseTemplate::new(403).set_body_json(json!({"errors": [{"detail": "Not entitled"}]}))
    }

    #[test]
    fn decode_bts_manifest_parses_fields_and_rejects_bad_input() {
        let encoded = bts_manifest(
            "flac",
            Some("NONE"),
            &["https://cdn.example/a.flac", "https://cdn.example/b.flac"],
        );
        let manifest = decode_bts_manifest(&encoded).expect("valid BTS manifest");
        assert_eq!(manifest.codecs, "flac");
        assert_eq!(manifest.encryption_type.as_deref(), Some("NONE"));
        assert_eq!(
            manifest.urls,
            vec![
                "https://cdn.example/a.flac".to_owned(),
                "https://cdn.example/b.flac".to_owned()
            ]
        );

        assert!(
            matches!(
                decode_bts_manifest("!!!not base64!!!"),
                Err(ApiError::Transport(_))
            ),
            "invalid base64 must map to Transport"
        );
        let bad_json = base64::engine::general_purpose::STANDARD.encode("{not json");
        assert!(
            matches!(decode_bts_manifest(&bad_json), Err(ApiError::Transport(_))),
            "invalid manifest JSON must map to Transport"
        );
    }

    #[tokio::test]
    async fn lossless_bts_flac_single_url_returns_stream_info_with_query_params() {
        let server = MockServer::start().await;
        mount_tier(
            &server,
            "LOSSLESS",
            bts_response(
                "flac",
                Some("NONE"),
                &["https://cdn.example/track-123.flac"],
                Some(16),
                Some(44100),
            ),
        )
        .await;

        let (client, _rx) = test_client(&server);
        let info = client
            .resolve_stream(123, QualityPref::LosslessPreferred)
            .await
            .expect("lossless FLAC BTS manifest should resolve");

        assert_eq!(
            info,
            StreamInfo {
                urls: vec!["https://cdn.example/track-123.flac".to_owned()],
                codec: StreamCodec::Flac,
                tier: StreamTier::Lossless,
                delivered: DeliveredQuality {
                    bit_depth: Some(16),
                    sample_rate: Some(44100),
                },
            }
        );

        let requests = requests_to(&server, TRACK_PATH).await;
        assert_eq!(requests.len(), 1, "LOSSLESS succeeded on the first tier");
        assert_eq!(
            query_pairs(&requests[0]),
            vec![
                ("countryCode".to_owned(), "US".to_owned()),
                ("audioquality".to_owned(), "LOSSLESS".to_owned()),
                ("playbackmode".to_owned(), "STREAM".to_owned()),
                ("assetpresentation".to_owned(), "FULL".to_owned()),
                ("immersiveaudio".to_owned(), "false".to_owned()),
                ("sessionId".to_owned(), "sess".to_owned()),
            ]
        );
    }

    #[tokio::test]
    async fn lossless_multi_url_flac_keeps_all_urls_in_order() {
        let server = MockServer::start().await;
        let urls = [
            "https://cdn.example/part-1.flac",
            "https://cdn.example/part-2.flac",
            "https://cdn.example/part-3.flac",
        ];
        mount_tier(
            &server,
            "LOSSLESS",
            bts_response("flac", None, &urls, Some(24), Some(96000)),
        )
        .await;

        let (client, _rx) = test_client(&server);
        let info = client
            .resolve_stream(123, QualityPref::LosslessPreferred)
            .await
            .expect("multi-segment FLAC should resolve");

        assert_eq!(
            info.urls,
            vec![
                "https://cdn.example/part-1.flac".to_owned(),
                "https://cdn.example/part-2.flac".to_owned(),
                "https://cdn.example/part-3.flac".to_owned(),
            ],
            "every FLAC segment URL is kept in manifest order"
        );
        assert_eq!(info.codec, StreamCodec::Flac);
        assert_eq!(info.tier, StreamTier::Lossless);
        assert_eq!(
            info.delivered,
            DeliveredQuality {
                bit_depth: Some(24),
                sample_rate: Some(96000),
            }
        );
        assert_eq!(requests_to(&server, TRACK_PATH).await.len(), 1);
    }

    #[tokio::test]
    async fn lossless_403_falls_back_to_high_aac() {
        let server = MockServer::start().await;
        mount_tier(&server, "LOSSLESS", forbidden()).await;
        mount_tier(
            &server,
            "HIGH",
            bts_response(
                "mp4a.40.2",
                Some("NONE"),
                &["https://cdn.example/track-123.m4a"],
                None,
                Some(44100),
            ),
        )
        .await;

        let (client, _rx) = test_client(&server);
        let info = client
            .resolve_stream(123, QualityPref::LosslessPreferred)
            .await
            .expect("403 on LOSSLESS should fall back to HIGH");

        assert_eq!(
            info,
            StreamInfo {
                urls: vec!["https://cdn.example/track-123.m4a".to_owned()],
                codec: StreamCodec::Aac,
                tier: StreamTier::High,
                delivered: DeliveredQuality {
                    bit_depth: None,
                    sample_rate: Some(44100),
                },
            }
        );

        let requests = requests_to(&server, TRACK_PATH).await;
        assert_eq!(requests.len(), 2);
        assert_eq!(query_values(&requests[0], "audioquality"), ["LOSSLESS"]);
        assert_eq!(query_values(&requests[1], "audioquality"), ["HIGH"]);
    }

    #[tokio::test]
    async fn high_accepts_mp4a_and_keeps_first_url() {
        let server = MockServer::start().await;
        mount_tier(
            &server,
            "HIGH",
            bts_response(
                "mp4a.40.2",
                None,
                &[
                    "https://cdn.example/first.m4a",
                    "https://cdn.example/second.m4a",
                    "https://cdn.example/third.m4a",
                ],
                None,
                Some(44100),
            ),
        )
        .await;

        let (client, _rx) = test_client(&server);
        let info = client
            .resolve_stream(123, QualityPref::High)
            .await
            .expect("mp4a BTS manifest should be accepted at HIGH");

        assert_eq!(
            info.urls,
            vec!["https://cdn.example/first.m4a".to_owned()],
            "HIGH keeps only the first URL"
        );
        assert_eq!(info.codec, StreamCodec::Aac);
        assert_eq!(info.tier, StreamTier::High);
        assert_eq!(
            info.delivered,
            DeliveredQuality {
                bit_depth: None,
                sample_rate: Some(44100),
            }
        );
        let requests = requests_to(&server, TRACK_PATH).await;
        assert_eq!(requests.len(), 1);
        assert_eq!(query_values(&requests[0], "audioquality"), ["HIGH"]);
    }

    #[tokio::test]
    async fn dash_or_unknown_mime_skips_to_next_tier() {
        for mime in ["application/dash+xml", "application/octet-stream"] {
            let server = MockServer::start().await;
            // The manifest is deliberately not valid base64: unsupported MIME
            // types must be skipped before any decoding is attempted.
            mount_tier(
                &server,
                "LOSSLESS",
                ResponseTemplate::new(200).set_body_json(playback_info(
                    "!!!not-base64!!!",
                    mime,
                    Some(16),
                    Some(44100),
                )),
            )
            .await;
            mount_tier(
                &server,
                "HIGH",
                bts_response(
                    "mp4a.40.2",
                    None,
                    &["https://cdn.example/track-123.m4a"],
                    None,
                    Some(44100),
                ),
            )
            .await;

            let (client, _rx) = test_client(&server);
            let info = client
                .resolve_stream(123, QualityPref::LosslessPreferred)
                .await
                .unwrap_or_else(|err| panic!("{mime} should be skipped: {err:?}"));

            assert_eq!(info.tier, StreamTier::High, "{mime}");
            assert_eq!(info.codec, StreamCodec::Aac, "{mime}");
            assert_eq!(
                info.urls,
                vec!["https://cdn.example/track-123.m4a".to_owned()],
                "{mime}"
            );

            let requests = requests_to(&server, TRACK_PATH).await;
            assert_eq!(requests.len(), 2, "{mime}");
            assert_eq!(query_values(&requests[0], "audioquality"), ["LOSSLESS"]);
            assert_eq!(query_values(&requests[1], "audioquality"), ["HIGH"]);
        }
    }

    #[tokio::test]
    async fn lossless_non_flac_bts_skips_to_high() {
        let scenarios: [(&str, Option<&str>, &[&str]); 3] = [
            ("mp4a.40.2", None, &["https://cdn.example/downgraded"]),
            (
                "flac",
                Some("CENC"),
                &["https://cdn.example/encrypted.flac"],
            ),
            ("flac", Some("NONE"), &[]),
        ];
        for (codecs, encryption, urls) in scenarios {
            let server = MockServer::start().await;
            mount_tier(
                &server,
                "LOSSLESS",
                bts_response(codecs, encryption, urls, Some(16), Some(44100)),
            )
            .await;
            mount_tier(
                &server,
                "HIGH",
                bts_response(
                    "mp4a.40.2",
                    Some("NONE"),
                    &["https://cdn.example/track-123.m4a"],
                    None,
                    Some(44100),
                ),
            )
            .await;

            let (client, _rx) = test_client(&server);
            let info = client
                .resolve_stream(123, QualityPref::LosslessPreferred)
                .await
                .unwrap_or_else(|err| {
                    panic!("{codecs}/{encryption:?}/{urls:?} should be skipped: {err:?}")
                });

            assert_eq!(info.tier, StreamTier::High, "{codecs}/{encryption:?}");
            assert_eq!(info.codec, StreamCodec::Aac, "{codecs}/{encryption:?}");
            assert_eq!(
                info.urls,
                vec!["https://cdn.example/track-123.m4a".to_owned()]
            );

            let requests = requests_to(&server, TRACK_PATH).await;
            assert_eq!(requests.len(), 2);
            assert_eq!(query_values(&requests[0], "audioquality"), ["LOSSLESS"]);
            assert_eq!(query_values(&requests[1], "audioquality"), ["HIGH"]);
        }
    }

    #[tokio::test]
    async fn all_tiers_403_is_api_error_not_panic() {
        let server = MockServer::start().await;
        mount_tier(&server, "LOSSLESS", forbidden()).await;
        mount_tier(&server, "HIGH", forbidden()).await;

        let (client, _rx) = test_client(&server);
        let err = client
            .resolve_stream(123, QualityPref::LosslessPreferred)
            .await
            .expect_err("no entitled tier must be an error");

        match err {
            ApiError::Api { status, message } => {
                assert_eq!(status, 403);
                assert_eq!(message, "no stream available for track 123");
            }
            other => panic!("expected Api 403, got {other:?}"),
        }
        assert_eq!(requests_to(&server, TRACK_PATH).await.len(), 2);
    }

    #[tokio::test]
    async fn pref_high_only_requests_high() {
        let server = MockServer::start().await;
        mount_tier(
            &server,
            "HIGH",
            bts_response(
                "mp4a.40.2",
                None,
                &["https://cdn.example/track-123.m4a"],
                None,
                Some(44100),
            ),
        )
        .await;

        let (client, _rx) = test_client(&server);
        let info = client
            .resolve_stream(123, QualityPref::High)
            .await
            .expect("HIGH preference should resolve with HIGH");

        assert_eq!(info.codec, StreamCodec::Aac);
        assert_eq!(info.tier, StreamTier::High);
        assert_eq!(
            info.delivered,
            DeliveredQuality {
                bit_depth: None,
                sample_rate: Some(44100),
            }
        );

        let requests = requests_to(&server, TRACK_PATH).await;
        assert_eq!(requests.len(), 1, "HIGH preference never asks for LOSSLESS");
        assert_eq!(query_values(&requests[0], "audioquality"), ["HIGH"]);
    }

    #[tokio::test]
    async fn stream_401_refreshes_once_and_retries() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path(TRACK_PATH))
            .and(bearer_token("test-token"))
            .and(query_param("audioquality", "LOSSLESS"))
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
                "access_token": "stream-access",
                "refresh_token": "refresh-2",
                "expires_in": 3600
            })))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/v1/sessions"))
            .and(bearer_token("stream-access"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "sessionId": "sess-new",
                "userId": 7,
                "countryCode": "UY"
            })))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path(TRACK_PATH))
            .and(bearer_token("stream-access"))
            .and(query_param("countryCode", "UY"))
            .and(query_param("audioquality", "LOSSLESS"))
            .and(query_param("sessionId", "sess-new"))
            .respond_with(bts_response(
                "flac",
                Some("NONE"),
                &["https://cdn.example/track-123.flac"],
                Some(16),
                Some(44100),
            ))
            .expect(1)
            .mount(&server)
            .await;

        let (client, mut rx) = test_client(&server);
        let info = client
            .resolve_stream(123, QualityPref::LosslessPreferred)
            .await
            .expect("401 should trigger one refresh and retry");

        assert_eq!(info.codec, StreamCodec::Flac);
        assert_eq!(info.tier, StreamTier::Lossless);
        assert_eq!(
            info.urls,
            vec!["https://cdn.example/track-123.flac".to_owned()]
        );

        assert_eq!(requests_to(&server, "/oauth2/token").await.len(), 1);
        let track_requests = requests_to(&server, TRACK_PATH).await;
        assert_eq!(track_requests.len(), 2, "original call + one retry");
        assert_eq!(query_values(&track_requests[0], "sessionId"), ["sess"]);
        assert_eq!(
            query_values(&track_requests[1], "sessionId"),
            ["sess-new"],
            "the retried request must use the session refreshed after the 401"
        );
        assert_eq!(query_values(&track_requests[0], "countryCode"), ["US"]);
        assert_eq!(
            query_values(&track_requests[1], "countryCode"),
            ["UY"],
            "the retried request must use the refreshed country code"
        );
        assert_eq!(client.session_id().as_deref(), Some("sess-new"));
        assert_eq!(
            query_values(&track_requests[0], "audioquality"),
            ["LOSSLESS"]
        );
        assert_eq!(
            query_values(&track_requests[1], "audioquality"),
            ["LOSSLESS"]
        );
        let update = rx.try_recv().expect("refresh emits token update");
        assert_eq!(update.access_token, "stream-access");
    }

    #[tokio::test]
    async fn stream_transport_error_is_transport() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind ephemeral port");
        let address = listener.local_addr().expect("local address");
        drop(listener);
        let base = format!("http://{address}");
        let endpoints = Endpoints {
            auth: format!("{base}/oauth2"),
            v1: format!("{base}/v1"),
            v2: format!("{base}/v2"),
        };
        let (tx, _rx) = unbounded_channel();
        let client = ApiClient::new(&test_config(), endpoints, tx);

        let err = client
            .resolve_stream(123, QualityPref::LosslessPreferred)
            .await
            .expect_err("unreachable v1 endpoint must be a transport error");
        assert!(
            matches!(err, ApiError::Transport(_)),
            "expected Transport, got {err:?}"
        );
    }

    /// Reads one HTTP/1.1 request (headers + declared body) from a raw socket.
    async fn read_raw_request(stream: &mut tokio::net::TcpStream) -> String {
        use tokio::io::AsyncReadExt as _;
        let mut buf = Vec::new();
        let mut chunk = [0u8; 2048];
        loop {
            match stream.read(&mut chunk).await {
                Ok(0) => break,
                Ok(n) => {
                    buf.extend_from_slice(&chunk[..n]);
                    if let Some(headers_end) = buf
                        .windows(4)
                        .position(|window| window == b"\r\n\r\n")
                        .map(|position| position + 4)
                    {
                        let headers =
                            String::from_utf8_lossy(&buf[..headers_end]).to_ascii_lowercase();
                        let content_length = headers
                            .lines()
                            .find_map(|line| line.strip_prefix("content-length:"))
                            .and_then(|value| value.trim().parse::<usize>().ok())
                            .unwrap_or(0);
                        while buf.len() < headers_end + content_length {
                            match stream.read(&mut chunk).await {
                                Ok(0) => break,
                                Ok(n) => buf.extend_from_slice(&chunk[..n]),
                                Err(_) => break,
                            }
                        }
                        break;
                    }
                }
                Err(_) => break,
            }
        }
        String::from_utf8_lossy(&buf).into_owned()
    }

    /// Serves `responses` in order over fresh local connections and returns
    /// the base URL plus a task yielding the raw requests received.
    async fn raw_sequence(
        responses: Vec<String>,
    ) -> (String, tokio::task::JoinHandle<Vec<String>>) {
        use tokio::io::AsyncWriteExt as _;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind raw listener");
        let address = listener.local_addr().expect("local address");
        let handle = tokio::spawn(async move {
            let mut requests = Vec::new();
            for response in responses {
                let (mut stream, _) = listener.accept().await.expect("accept raw client");
                requests.push(read_raw_request(&mut stream).await);
                stream
                    .write_all(response.as_bytes())
                    .await
                    .expect("write raw response");
                let _ = stream.shutdown().await;
            }
            requests
        });
        (format!("http://{address}"), handle)
    }

    async fn finish_raw(handle: tokio::task::JoinHandle<Vec<String>>) -> Vec<String> {
        tokio::time::timeout(std::time::Duration::from_secs(5), handle)
            .await
            .expect("raw server timed out")
            .expect("raw server task")
    }

    fn raw_http(status_line: &str, body: &str, truncated: bool) -> String {
        let declared = if truncated {
            body.len() + 64
        } else {
            body.len()
        };
        format!(
            "HTTP/1.1 {status_line}\r\nContent-Type: application/json\r\nContent-Length: {declared}\r\nConnection: close\r\n\r\n{body}"
        )
    }

    fn client_for_base(base: &str) -> ApiClient {
        let endpoints = Endpoints {
            auth: format!("{base}/oauth2"),
            v1: format!("{base}/v1"),
            v2: format!("{base}/v2"),
        };
        let (tx, _rx) = unbounded_channel();
        ApiClient::new(&test_config(), endpoints, tx)
    }

    #[tokio::test]
    async fn stream_403_truncated_body_falls_back_to_high() {
        let high_body = playback_info(
            &bts_manifest("mp4a.40.2", None, &["https://cdn.example/track-123.m4a"]),
            "application/vnd.tidal.bts",
            None,
            Some(44100),
        )
        .to_string();
        let (base, server_task) = raw_sequence(vec![
            raw_http(
                "403 Forbidden",
                "{\"errors\":[{\"detail\":\"Not entitled",
                true,
            ),
            raw_http("200 OK", &high_body, false),
        ])
        .await;

        let client = client_for_base(&base);
        let info = client
            .resolve_stream(123, QualityPref::LosslessPreferred)
            .await
            .expect("a truncated 403 body must still count as tier-not-entitled");

        assert_eq!(info.tier, StreamTier::High);
        assert_eq!(info.codec, StreamCodec::Aac);
        assert_eq!(
            info.urls,
            vec!["https://cdn.example/track-123.m4a".to_owned()]
        );

        let requests = finish_raw(server_task).await;
        assert_eq!(requests.len(), 2);
        assert!(
            requests[0].starts_with("GET /v1/tracks/123/playbackinfopostpaywall?"),
            "{}",
            requests[0]
        );
        assert!(
            requests[0].contains("audioquality=LOSSLESS"),
            "{}",
            requests[0]
        );
        assert!(requests[1].contains("audioquality=HIGH"), "{}", requests[1]);
    }

    #[tokio::test]
    async fn stream_retry_401_truncated_body_is_unauthorized() {
        let (base, server_task) = raw_sequence(vec![
            raw_http(
                "401 Unauthorized",
                "{\"errors\":[{\"detail\":\"Token expired\"}]}",
                false,
            ),
            raw_http(
                "200 OK",
                "{\"access_token\":\"retry-access\",\"refresh_token\":\"refresh-2\",\"expires_in\":3600}",
                false,
            ),
            raw_http(
                "200 OK",
                "{\"sessionId\":\"sess\",\"userId\":7,\"countryCode\":\"US\"}",
                false,
            ),
            raw_http(
                "401 Unauthorized",
                "{\"errors\":[{\"detail\":\"Still rejected",
                true,
            ),
        ])
        .await;

        let client = client_for_base(&base);
        let err = client
            .resolve_stream(123, QualityPref::LosslessPreferred)
            .await
            .expect_err("a truncated 401 body on retry must stay Unauthorized");

        match err {
            ApiError::Unauthorized(message) => {
                assert!(message.contains("401"), "{message}");
            }
            other => panic!("expected Unauthorized, got {other:?}"),
        }

        let requests = finish_raw(server_task).await;
        assert_eq!(requests.len(), 4);
        assert!(
            requests[1].starts_with("POST /oauth2/token"),
            "{}",
            requests[1]
        );
        assert!(
            requests[2].starts_with("GET /v1/sessions"),
            "{}",
            requests[2]
        );
        assert!(
            requests[3].starts_with("GET /v1/tracks/123/playbackinfopostpaywall?"),
            "{}",
            requests[3]
        );
        assert!(
            requests[3]
                .to_ascii_lowercase()
                .contains("bearer retry-access"),
            "{}",
            requests[3]
        );
    }

    #[tokio::test]
    async fn stream_transport_error_strips_request_url_and_session_id() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind ephemeral port");
        let address = listener.local_addr().expect("local address");
        drop(listener);
        let base = format!("http://{address}");
        let client = client_for_base(&base);

        let err = client
            .resolve_stream(98765, QualityPref::LosslessPreferred)
            .await
            .expect_err("unreachable playback endpoint must be a transport error");

        match err {
            ApiError::Transport(message) => {
                assert!(
                    !message.contains(&address.to_string()),
                    "URL leaked: {message}"
                );
                assert!(!message.contains("127.0.0.1"), "host leaked: {message}");
                assert!(
                    !message.contains("playbackinfopostpaywall"),
                    "path leaked: {message}"
                );
                assert!(!message.contains("98765"), "track id leaked: {message}");
                assert!(
                    !message.contains("sessionId"),
                    "session param leaked: {message}"
                );
                assert!(
                    !message.contains("=sess"),
                    "session value leaked: {message}"
                );
                assert!(!message.contains("countryCode"), "query leaked: {message}");
            }
            other => panic!("expected Transport, got {other:?}"),
        }
    }
}
