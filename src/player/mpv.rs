//! Integración con el proceso `mpv`: búsqueda del ejecutable, named pipe de
//! IPC en Windows, argumentos de lanzamiento y codificación/decodificación de
//! mensajes JSON por línea.

use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::player::PlayerEvent;

/// Cliente del named pipe de mpv (en Windows, `NamedPipeClient` de tokio).
#[cfg(windows)]
pub(crate) type PipeClient = tokio::net::windows::named_pipe::NamedPipeClient;

/// En plataformas no Windows el reproductor no está soportado; este alias
/// mantiene el módulo compilable sin `tokio::net::windows`.
#[cfg(not(windows))]
pub(crate) type PipeClient = tokio::io::DuplexStream;

/// Property ids usados como `request_id` en las consultas `get_property`.
pub(crate) const PROP_TIME_POS: u64 = 1;
pub(crate) const PROP_DURATION: u64 = 2;
pub(crate) const PROP_PAUSE: u64 = 3;
pub(crate) const PROP_AUDIO_PARAMS: u64 = 4;
pub(crate) const PROP_AUDIO_CODEC: u64 = 5;
pub(crate) const PROP_VOLUME: u64 = 6;

/// Nombre por defecto del pipe: incluye el PID de la app para permitir varias
/// instancias simultáneas.
pub(crate) fn default_pipe_name() -> String {
    pipe_name_for(std::process::id())
}

pub(crate) fn pipe_name_for(pid: u32) -> String {
    format!(r"\\.\pipe\tidal-desktop-mpv-{pid}")
}

/// Busca `mpv.exe` en el orden documentado: `<exe_dir>\mpv\mpv.exe`,
/// `<exe_dir>\mpv.exe`, `%LOCALAPPDATA%\tidal-desktop\mpv\mpv.exe` y `PATH`.
pub fn find_mpv() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok();
    let exe_dir = exe.as_deref().and_then(Path::parent);
    let local_app_data = std::env::var_os("LOCALAPPDATA").map(PathBuf::from);
    let path_var = std::env::var_os("PATH");
    find_mpv_search(exe_dir, local_app_data.as_deref(), path_var.as_deref())
}

#[allow(dead_code)] // Seam testeable de `find_mpv`; lo ejercitan los tests unitarios.
pub(crate) fn find_mpv_in(
    exe_dir: &Path,
    local_app_data: Option<&Path>,
    path_var: Option<&OsStr>,
) -> Option<PathBuf> {
    find_mpv_search(Some(exe_dir), local_app_data, path_var)
}

fn find_mpv_search(
    exe_dir: Option<&Path>,
    local_app_data: Option<&Path>,
    path_var: Option<&OsStr>,
) -> Option<PathBuf> {
    if let Some(dir) = exe_dir {
        let bundled = dir.join("mpv").join("mpv.exe");
        if bundled.is_file() {
            return Some(bundled);
        }
        let beside = dir.join("mpv.exe");
        if beside.is_file() {
            return Some(beside);
        }
    }
    if let Some(local) = local_app_data {
        let managed = local.join("tidal-desktop").join("mpv").join("mpv.exe");
        if managed.is_file() {
            return Some(managed);
        }
    }
    if let Some(path) = path_var {
        for entry in std::env::split_paths(path) {
            // Una entrada vacía en PATH resolvería relativo al cwd; se ignora.
            if entry.as_os_str().is_empty() {
                continue;
            }
            let candidate = entry.join("mpv.exe");
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    None
}

/// Argumentos exactos de lanzamiento de mpv (uno por argumento).
pub(crate) fn mpv_args(pipe_name: &str) -> Vec<String> {
    vec![
        "--no-video".to_owned(),
        "--idle=yes".to_owned(),
        "--keep-open=no".to_owned(),
        format!("--input-ipc-server={pipe_name}"),
        "--really-quiet".to_owned(),
        "--prefetch-playlist=yes".to_owned(),
        "--load-scripts=no".to_owned(),
        "--volume-max=100".to_owned(),
        "--cache=yes".to_owned(),
        "--demuxer-max-bytes=150MiB".to_owned(),
        "--demuxer-readahead-secs=60".to_owned(),
        "--force-window=no".to_owned(),
        "--audio-display=no".to_owned(),
        "--osc=no".to_owned(),
    ]
}

/// Conecta al named pipe de mpv reintentando cada 100 ms hasta `total_timeout`.
#[cfg(windows)]
pub(crate) async fn connect_pipe(
    pipe: &str,
    total_timeout: Duration,
) -> Result<PipeClient, String> {
    use tokio::net::windows::named_pipe::ClientOptions;

    let deadline = tokio::time::Instant::now() + total_timeout;
    let mut last_error: String;
    loop {
        match ClientOptions::new().open(pipe) {
            Ok(client) => return Ok(client),
            Err(err) => last_error = err.to_string(),
        }
        let now = tokio::time::Instant::now();
        if now >= deadline {
            return Err(format!(
                "no se pudo conectar al pipe de mpv ({pipe}) en {} ms: {last_error}",
                total_timeout.as_millis()
            ));
        }
        tokio::time::sleep((deadline - now).min(Duration::from_millis(100))).await;
    }
}

#[cfg(not(windows))]
pub(crate) async fn connect_pipe(
    _pipe: &str,
    _total_timeout: Duration,
) -> Result<PipeClient, String> {
    Err("los named pipes solo están disponibles en Windows".to_owned())
}

fn encode_command(command: serde_json::Value) -> String {
    let mut line = serde_json::json!({ "command": command }).to_string();
    line.push('\n');
    line
}

fn get_property_line(property: &str, request_id: u64) -> String {
    encode_command(serde_json::json!([
        "get_property",
        property,
        "request_id",
        request_id
    ]))
}

/// `Play`: carga reemplazando lo actual y despausa.
pub(crate) fn play_lines(uri: &str) -> Vec<String> {
    vec![
        encode_command(serde_json::json!(["loadfile", uri, "replace"])),
        encode_command(serde_json::json!(["set_property", "pause", false])),
    ]
}

/// `SetNext`: limpia la cola y agrega la pista como siguiente.
pub(crate) fn set_next_lines(uri: &str) -> Vec<String> {
    vec![
        clear_next_line(),
        encode_command(serde_json::json!(["loadfile", uri, "append"])),
    ]
}

pub(crate) fn clear_next_line() -> String {
    encode_command(serde_json::json!(["playlist-clear"]))
}

/// `TogglePause`: alterna pausa y consulta el estado inmediatamente.
pub(crate) fn toggle_pause_lines() -> Vec<String> {
    vec![
        encode_command(serde_json::json!(["cycle", "pause"])),
        get_property_line("pause", PROP_PAUSE),
    ]
}

/// `SetPaused`: fija pausa y consulta el estado inmediatamente.
pub(crate) fn set_paused_lines(paused: bool) -> Vec<String> {
    vec![
        encode_command(serde_json::json!(["set_property", "pause", paused])),
        get_property_line("pause", PROP_PAUSE),
    ]
}

/// `Seek`: salto absoluto en segundos y consulta inmediata de `time-pos`.
pub(crate) fn seek_lines(secs: f64) -> Vec<String> {
    vec![
        encode_command(serde_json::json!(["seek", secs, "absolute"])),
        get_property_line("time-pos", PROP_TIME_POS),
    ]
}

pub(crate) fn change_volume_line(delta: i8) -> String {
    encode_command(serde_json::json!(["add", "volume", delta]))
}

pub(crate) fn set_volume_line(volume: u8) -> String {
    encode_command(serde_json::json!(["set_property", "volume", volume]))
}

pub(crate) fn stop_line() -> String {
    encode_command(serde_json::json!(["stop"]))
}

/// Consultas de polling: sólo con pista activa y sin pausa.
pub(crate) fn poll_lines(active: bool, paused: bool) -> Vec<String> {
    if !active || paused {
        return Vec::new();
    }
    [
        ("time-pos", PROP_TIME_POS),
        ("duration", PROP_DURATION),
        ("pause", PROP_PAUSE),
        ("audio-params", PROP_AUDIO_PARAMS),
        ("audio-codec", PROP_AUDIO_CODEC),
        ("volume", PROP_VOLUME),
    ]
    .into_iter()
    .map(|(property, request_id)| get_property_line(property, request_id))
    .collect()
}

/// Traduce una línea JSON de mpv a un [`PlayerEvent`]. Líneas malformadas,
/// eventos desconocidos, respuestas de error o `request_id` desconocidos → `None`.
pub(crate) fn parse_ipc_line(line: &str) -> Option<PlayerEvent> {
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return None;
    }
    let value: serde_json::Value = serde_json::from_str(trimmed).ok()?;
    let object = value.as_object()?;

    if let Some(event) = object.get("event").and_then(|value| value.as_str()) {
        return match event {
            "file-loaded" => Some(PlayerEvent::Started),
            "end-file" => {
                let eof = object.get("reason").and_then(|value| value.as_str()) == Some("eof");
                eof.then_some(PlayerEvent::TrackEnded)
            }
            _ => None,
        };
    }

    let request_id = object.get("request_id")?.as_u64()?;
    if let Some(error) = object.get("error").and_then(|value| value.as_str())
        && error != "success"
    {
        return None;
    }
    let data = object.get("data")?;
    match request_id {
        PROP_TIME_POS => Some(PlayerEvent::Position(data.as_f64()?)),
        PROP_DURATION => Some(PlayerEvent::Duration(data.as_f64()?)),
        PROP_PAUSE => Some(PlayerEvent::Paused(data.as_bool()?)),
        PROP_AUDIO_PARAMS => {
            let samplerate = data.get("samplerate")?;
            let samplerate = samplerate.as_u64().or_else(|| {
                samplerate
                    .as_f64()
                    .filter(|rate| *rate >= 0.0)
                    .map(|rate| rate as u64)
            })?;
            Some(PlayerEvent::SampleRate(u32::try_from(samplerate).ok()?))
        }
        PROP_AUDIO_CODEC => Some(PlayerEvent::Codec(data.as_str()?.to_owned())),
        PROP_VOLUME => {
            let volume = data.as_f64()?;
            if !volume.is_finite() {
                return None;
            }
            Some(PlayerEvent::Volume(volume.round().clamp(0.0, 100.0) as u8))
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::player::PlayerEvent;
    use std::ffi::{OsStr, OsString};
    use std::fs;
    use std::path::Path;
    use std::time::{Duration, Instant};

    fn touch(path: &Path) {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(path, b"").unwrap();
    }

    #[test]
    fn find_mpv_in_prefers_exe_dir_then_localappdata_then_path() {
        let root = tempfile::tempdir().unwrap();
        let root = root.path();
        let exe_dir = root.join("exe");
        let local = root.join("local");
        let path_dir_a = root.join("path_a");
        let path_dir_b = root.join("path_b");
        fs::create_dir_all(&exe_dir).unwrap();
        fs::create_dir_all(&local).unwrap();
        fs::create_dir_all(&path_dir_a).unwrap();
        fs::create_dir_all(&path_dir_b).unwrap();

        let bundled = exe_dir.join("mpv").join("mpv.exe");
        let beside = exe_dir.join("mpv.exe");
        let managed = local.join("tidal-desktop").join("mpv").join("mpv.exe");
        let on_path = path_dir_b.join("mpv.exe");
        let path_var = std::env::join_paths([&path_dir_a, &path_dir_b]).unwrap();
        let path_os = path_var.as_os_str();

        assert_eq!(
            find_mpv_in(&exe_dir, Some(local.as_path()), Some(path_os)),
            None
        );

        touch(&on_path);
        assert_eq!(
            find_mpv_in(&exe_dir, Some(local.as_path()), Some(path_os)),
            Some(on_path.clone())
        );
        // PATH vacío no debe resolver `mpv.exe` relativo al directorio actual.
        assert_eq!(
            find_mpv_in(&exe_dir, Some(local.as_path()), Some(OsStr::new(""))),
            None
        );

        touch(&managed);
        assert_eq!(
            find_mpv_in(&exe_dir, Some(local.as_path()), Some(path_os)),
            Some(managed.clone())
        );

        touch(&beside);
        assert_eq!(
            find_mpv_in(&exe_dir, Some(local.as_path()), Some(path_os)),
            Some(beside.clone())
        );

        touch(&bundled);
        assert_eq!(
            find_mpv_in(&exe_dir, Some(local.as_path()), Some(path_os)),
            Some(bundled.clone())
        );
        assert_eq!(find_mpv_in(&exe_dir, None, None), Some(bundled));
        assert_eq!(
            find_mpv_in(
                root,
                Some(local.as_path()),
                Some(OsString::new().as_os_str())
            ),
            Some(managed)
        );
    }

    #[test]
    fn parse_ipc_line_maps_events_and_property_ids() {
        assert_eq!(
            parse_ipc_line(r#"{"event":"file-loaded"}"#),
            Some(PlayerEvent::Started)
        );
        assert_eq!(
            parse_ipc_line(r#"{"event":"end-file","reason":"eof"}"#),
            Some(PlayerEvent::TrackEnded)
        );
        for ignored in [
            r#"{"event":"end-file","reason":"stop"}"#,
            r#"{"event":"end-file","reason":"quit"}"#,
            r#"{"event":"end-file","reason":"error"}"#,
            r#"{"event":"end-file","reason":"redirect"}"#,
            r#"{"event":"end-file"}"#,
            r#"{"event":"idle"}"#,
            r#"{"event":"pause"}"#,
        ] {
            assert_eq!(parse_ipc_line(ignored), None, "debe ignorar {ignored}");
        }

        assert_eq!(
            parse_ipc_line(r#"{"data":12.5,"error":"success","request_id":1}"#),
            Some(PlayerEvent::Position(12.5))
        );
        assert_eq!(
            parse_ipc_line(r#"{"data":240.0,"error":"success","request_id":2}"#),
            Some(PlayerEvent::Duration(240.0))
        );
        assert_eq!(
            parse_ipc_line(r#"{"data":true,"error":"success","request_id":3}"#),
            Some(PlayerEvent::Paused(true))
        );
        assert_eq!(
            parse_ipc_line(r#"{"data":false,"error":"success","request_id":3}"#),
            Some(PlayerEvent::Paused(false))
        );
        assert_eq!(
            parse_ipc_line(
                r#"{"data":{"channel-count":2,"format":"floatp","samplerate":44100},"error":"success","request_id":4}"#
            ),
            Some(PlayerEvent::SampleRate(44100))
        );
        assert_eq!(
            parse_ipc_line(r#"{"data":"flac","error":"success","request_id":5}"#),
            Some(PlayerEvent::Codec("flac".to_owned()))
        );
        assert_eq!(
            parse_ipc_line(r#"{"data":73.6,"error":"success","request_id":6}"#),
            Some(PlayerEvent::Volume(74))
        );
        assert_eq!(
            parse_ipc_line(r#"{"data":150.0,"error":"success","request_id":6}"#),
            Some(PlayerEvent::Volume(100))
        );
        assert_eq!(
            parse_ipc_line(r#"{"data":-3.0,"error":"success","request_id":6}"#),
            Some(PlayerEvent::Volume(0))
        );

        for none in [
            "",
            "   ",
            "no es json",
            "{",
            "[]",
            "\"texto\"",
            "{}",
            r#"{"data":1.0,"error":"success","request_id":7}"#,
            r#"{"data":1.0,"error":"success","request_id":0}"#,
            r#"{"error":"success"}"#,
            r#"{"request_id":1,"error":"property unavailable"}"#,
            r#"{"data":null,"error":"success","request_id":1}"#,
            r#"{"data":"x","error":"success","request_id":1}"#,
            r#"{"data":{"channel-count":2},"error":"success","request_id":4}"#,
            r#"{"data":null,"error":"success","request_id":5}"#,
            r#"{"data":null,"error":"success","request_id":6}"#,
        ] {
            assert_eq!(
                parse_ipc_line(none),
                None,
                "debe devolver None para {none:?}"
            );
        }
    }

    #[tokio::test]
    async fn connect_pipe_times_out_when_pipe_absent() {
        let pipe = format!(
            r"\\.\pipe\tidal-desktop-inexistente-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        );
        let started = Instant::now();
        let result = connect_pipe(&pipe, Duration::from_millis(300)).await;
        assert!(result.is_err(), "un pipe inexistente no debe conectar");
        let elapsed = started.elapsed();
        assert!(
            elapsed >= Duration::from_millis(250),
            "debe reintentar hasta agotar el timeout: {elapsed:?}"
        );
        assert!(
            elapsed < Duration::from_secs(3),
            "no debe colgarse más allá del timeout: {elapsed:?}"
        );
    }

    #[test]
    fn launch_args_match_the_mpv_contract() {
        let pipe = r"\\.\pipe\tidal-desktop-mpv-4242";
        let args = mpv_args(pipe);
        let expected: Vec<String> = vec![
            "--no-video",
            "--idle=yes",
            "--keep-open=no",
            r"--input-ipc-server=\\.\pipe\tidal-desktop-mpv-4242",
            "--really-quiet",
            "--prefetch-playlist=yes",
            "--load-scripts=no",
            "--volume-max=100",
            "--cache=yes",
            "--demuxer-max-bytes=150MiB",
            "--demuxer-readahead-secs=60",
            "--force-window=no",
            "--audio-display=no",
            "--osc=no",
        ]
        .into_iter()
        .map(str::to_owned)
        .collect();
        assert_eq!(args, expected);
        assert_eq!(
            default_pipe_name(),
            format!(r"\\.\pipe\tidal-desktop-mpv-{}", std::process::id())
        );
    }

    #[test]
    fn command_lines_encode_expected_ipc_json() {
        let parse = |lines: Vec<String>| -> Vec<serde_json::Value> {
            lines
                .iter()
                .map(|line| {
                    assert!(line.ends_with('\n'), "cada comando termina en newline");
                    serde_json::from_str(line.trim_end()).unwrap()
                })
                .collect()
        };

        assert_eq!(
            parse(play_lines(r"C:\music\a.wav")),
            vec![
                serde_json::json!({"command": ["loadfile", r"C:\music\a.wav", "replace"]}),
                serde_json::json!({"command": ["set_property", "pause", false]}),
            ]
        );
        assert_eq!(
            parse(set_next_lines("https://cdn.example/x.flac")),
            vec![
                serde_json::json!({"command": ["playlist-clear"]}),
                serde_json::json!({"command": ["loadfile", "https://cdn.example/x.flac", "append"]}),
            ]
        );
        assert_eq!(
            parse(vec![clear_next_line()]),
            vec![serde_json::json!({"command": ["playlist-clear"]})]
        );
        assert_eq!(
            parse(toggle_pause_lines()),
            vec![
                serde_json::json!({"command": ["cycle", "pause"]}),
                serde_json::json!({"command": ["get_property", "pause", "request_id", 3]}),
            ]
        );
        assert_eq!(
            parse(set_paused_lines(true)),
            vec![
                serde_json::json!({"command": ["set_property", "pause", true]}),
                serde_json::json!({"command": ["get_property", "pause", "request_id", 3]}),
            ]
        );
        assert_eq!(
            parse(seek_lines(42.5)),
            vec![
                serde_json::json!({"command": ["seek", 42.5, "absolute"]}),
                serde_json::json!({"command": ["get_property", "time-pos", "request_id", 1]}),
            ]
        );
        assert_eq!(
            parse(vec![change_volume_line(-5)]),
            vec![serde_json::json!({"command": ["add", "volume", -5]})]
        );
        assert_eq!(
            parse(vec![set_volume_line(55)]),
            vec![serde_json::json!({"command": ["set_property", "volume", 55]})]
        );
        assert_eq!(
            parse(vec![stop_line()]),
            vec![serde_json::json!({"command": ["stop"]})]
        );
    }

    #[test]
    fn poll_lines_are_sent_only_when_active_and_not_paused() {
        assert!(poll_lines(false, false).is_empty());
        assert!(poll_lines(false, true).is_empty());
        assert!(poll_lines(true, true).is_empty());

        let lines = poll_lines(true, false);
        assert_eq!(lines.len(), 6);
        let parsed: Vec<serde_json::Value> = lines
            .iter()
            .map(|line| {
                assert!(line.ends_with('\n'));
                serde_json::from_str(line.trim_end()).unwrap()
            })
            .collect();
        let expected = [
            ("time-pos", 1),
            ("duration", 2),
            ("pause", 3),
            ("audio-params", 4),
            ("audio-codec", 5),
            ("volume", 6),
        ];
        for (value, (prop, id)) in parsed.iter().zip(expected) {
            assert_eq!(
                value,
                &serde_json::json!({"command": ["get_property", prop, "request_id", id]})
            );
        }
    }
}
