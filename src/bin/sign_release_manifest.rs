//! Build and Ed25519-sign the auto-update manifest for a GitHub release.
//!
//! Usage (from the repository root):
//! ```text
//! UPDATER_SIGNING_KEY=<base64 32-byte Ed25519 seed> \
//!   cargo run --release --locked --bin sign_release_manifest -- \
//!   --installer dist/RusTidal-Setup-1.0.0.exe --version 1.0.0 --tag v1.0.0 \
//!   --out-dir dist/release-assets
//! ```
//! Writes `latest.json` (the exact bytes covered by the signature) and
//! `latest.json.sig` (base64 Ed25519 signature over those exact manifest bytes).
//! The private key is read only from the environment and is never printed.
//!
//! This binary is part of the repository and uses the same locked crates as the
//! application, so the release signing step does not install unpinned packages.

use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use base64::Engine as _;
use ed25519_dalek::{Signer as _, SigningKey, VerifyingKey};
use serde::Serialize;
use sha2::{Digest, Sha256};

const EXPECTED_PUBLIC_KEY_B64: &str = "dqM7Lzrqa3cMdKo+zWLXDLFt8U5vhFqDDHjgIIstpMI=";
const MAX_INSTALLER_BYTES: u64 = 300 * 1024 * 1024;
const MAX_MANIFEST_BYTES: usize = 64 * 1024;
const DEFAULT_REPO: &str = "MaxiGP0/RusTidal-desktop";

#[derive(Debug, Serialize)]
struct Manifest {
    version: String,
    tag: String,
    published_at: String,
    notes_url: String,
    windows_installer: WindowsInstaller,
}

#[derive(Debug, Serialize)]
struct WindowsInstaller {
    url: String,
    sha256: String,
    size: u64,
}

struct Args {
    installer: PathBuf,
    version: String,
    tag: String,
    repo: String,
    out_dir: PathBuf,
}

fn parse_args() -> Result<Args, String> {
    let mut installer: Option<PathBuf> = None;
    let mut version: Option<String> = None;
    let mut tag: Option<String> = None;
    let mut repo = DEFAULT_REPO.to_owned();
    let mut out_dir: Option<PathBuf> = None;
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        let value = |args: &mut std::iter::Skip<std::env::Args>| {
            args.next()
                .ok_or_else(|| format!("missing value for {arg}"))
        };
        match arg.as_str() {
            "--installer" => installer = Some(PathBuf::from(value(&mut args)?)),
            "--version" => version = Some(value(&mut args)?),
            "--tag" => tag = Some(value(&mut args)?),
            "--repo" => repo = value(&mut args)?,
            "--out-dir" => out_dir = Some(PathBuf::from(value(&mut args)?)),
            other => return Err(format!("unknown argument: {other}")),
        }
    }
    Ok(Args {
        installer: installer.ok_or("--installer is required")?,
        version: version.ok_or("--version is required")?,
        tag: tag.ok_or("--tag is required")?,
        repo,
        out_dir: out_dir.ok_or("--out-dir is required")?,
    })
}

fn valid_version(version: &str) -> bool {
    let mut parts = version.split('.');
    let (Some(major), Some(minor), Some(patch), None) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return false;
    };
    [major, minor, patch].iter().all(|part| {
        !part.is_empty()
            && part.bytes().all(|b| b.is_ascii_digit())
            && (part.len() == 1 || !part.starts_with('0'))
    })
}

fn hex_lower(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        out.push(HEX[(byte >> 4) as usize] as char);
        out.push(HEX[(byte & 0x0f) as usize] as char);
    }
    out
}

fn sha256_file(path: &Path) -> Result<(u64, String), String> {
    let mut file = std::fs::File::open(path)
        .map_err(|err| format!("cannot open installer {}: {err}", path.display()))?;
    let mut hasher = Sha256::new();
    let mut buffer = [0u8; 64 * 1024];
    let mut size = 0u64;
    loop {
        let read = file
            .read(&mut buffer)
            .map_err(|err| format!("cannot read installer {}: {err}", path.display()))?;
        if read == 0 {
            break;
        }
        size = size.saturating_add(read as u64);
        if size > MAX_INSTALLER_BYTES {
            return Err(format!(
                "installer exceeds the {MAX_INSTALLER_BYTES}-byte updater limit"
            ));
        }
        hasher.update(&buffer[..read]);
    }
    if size == 0 {
        return Err("installer is empty".to_owned());
    }
    Ok((size, hex_lower(&hasher.finalize())))
}

fn build_manifest_bytes(
    version: &str,
    tag: &str,
    installer_name: &str,
    size: u64,
    sha256: &str,
    repo: &str,
    published_at: &str,
) -> Result<Vec<u8>, String> {
    if !valid_version(version) {
        return Err(format!("version must be X.Y.Z, got {version:?}"));
    }
    if tag != format!("v{version}") {
        return Err(format!("tag {tag:?} must equal 'v{version}'"));
    }
    if installer_name.is_empty()
        || installer_name
            .chars()
            .any(|c| c.is_whitespace() || c.is_control() || c == '/' || c == '\\')
    {
        return Err(format!("invalid installer file name: {installer_name:?}"));
    }
    let manifest = Manifest {
        version: version.to_owned(),
        tag: tag.to_owned(),
        published_at: published_at.to_owned(),
        notes_url: format!("https://github.com/{repo}/releases/tag/{tag}"),
        windows_installer: WindowsInstaller {
            url: format!("https://github.com/{repo}/releases/download/{tag}/{installer_name}"),
            sha256: sha256.to_ascii_lowercase(),
            size,
        },
    };
    let mut bytes = serde_json::to_vec_pretty(&manifest)
        .map_err(|err| format!("cannot serialize manifest: {err}"))?;
    bytes.push(b'\n');
    if bytes.len() > MAX_MANIFEST_BYTES {
        return Err(format!("manifest exceeds {MAX_MANIFEST_BYTES} bytes"));
    }
    Ok(bytes)
}

fn load_signing_key(secret_b64: &str, expected_public_b64: &str) -> Result<SigningKey, String> {
    let secret_b64 = secret_b64.trim();
    if secret_b64.is_empty() {
        return Err("UPDATER_SIGNING_KEY is not set".to_owned());
    }
    let seed = base64::engine::general_purpose::STANDARD
        .decode(secret_b64)
        .map_err(|_| "UPDATER_SIGNING_KEY is not valid base64".to_owned())?;
    let seed: [u8; 32] = seed.try_into().map_err(|bytes: Vec<u8>| {
        format!(
            "UPDATER_SIGNING_KEY must decode to 32 bytes, got {}",
            bytes.len()
        )
    })?;
    let signing_key = SigningKey::from_bytes(&seed);
    let public_raw = signing_key.verifying_key().to_bytes();
    let public_b64 = base64::engine::general_purpose::STANDARD.encode(public_raw);
    if public_b64 != expected_public_b64 {
        return Err(
            "UPDATER_SIGNING_KEY does not match the updater's embedded public key".to_owned(),
        );
    }
    Ok(signing_key)
}

fn sign_manifest(signing_key: &SigningKey, manifest_bytes: &[u8]) -> Result<String, String> {
    let signature = signing_key.sign(manifest_bytes);
    let verifying_key: VerifyingKey = signing_key.verifying_key();
    verifying_key
        .verify_strict(manifest_bytes, &signature)
        .map_err(|_| "internal error: generated signature failed verification".to_owned())?;
    Ok(base64::engine::general_purpose::STANDARD.encode(signature.to_bytes()))
}

fn run() -> Result<(), String> {
    let args = parse_args()?;
    if !valid_version(&args.version) {
        return Err(format!("version must be X.Y.Z, got {:?}", args.version));
    }
    if args.tag != format!("v{}", args.version) {
        return Err(format!("tag {:?} must equal 'v{}'", args.tag, args.version));
    }
    let installer = std::fs::canonicalize(&args.installer)
        .map_err(|err| format!("installer not found: {}: {err}", args.installer.display()))?;
    let metadata = std::fs::metadata(&installer)
        .map_err(|err| format!("cannot inspect installer {}: {err}", installer.display()))?;
    if !metadata.is_file() {
        return Err(format!("installer is not a file: {}", installer.display()));
    }
    let installer_name = installer
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| format!("invalid installer file name: {}", installer.display()))?;
    let (size, sha256) = sha256_file(&installer)?;
    let secret = std::env::var("UPDATER_SIGNING_KEY").unwrap_or_default();
    let signing_key = load_signing_key(&secret, EXPECTED_PUBLIC_KEY_B64)?;
    let published_at = chrono::Utc::now().format("%Y-%m-%dT%H:%M:%SZ").to_string();
    let manifest_bytes = build_manifest_bytes(
        &args.version,
        &args.tag,
        installer_name,
        size,
        &sha256,
        &args.repo,
        &published_at,
    )?;
    let signature_b64 = sign_manifest(&signing_key, &manifest_bytes)?;
    std::fs::create_dir_all(&args.out_dir)
        .map_err(|err| format!("cannot create {}: {err}", args.out_dir.display()))?;
    let manifest_path = args.out_dir.join("latest.json");
    let signature_path = args.out_dir.join("latest.json.sig");
    std::fs::write(&manifest_path, &manifest_bytes)
        .map_err(|err| format!("cannot write {}: {err}", manifest_path.display()))?;
    std::fs::write(&signature_path, signature_b64.as_bytes())
        .map_err(|err| format!("cannot write {}: {err}", signature_path.display()))?;
    println!(
        "manifest: {} ({} bytes)",
        manifest_path.display(),
        manifest_bytes.len()
    );
    println!(
        "signature: {} (64-byte Ed25519, base64)",
        signature_path.display()
    );
    println!("installer: {installer_name} size={size} sha256={sha256}");
    Ok(())
}

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("error: {err}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ephemeral_key() -> (SigningKey, String) {
        let signing_key = SigningKey::from_bytes(&[7u8; 32]);
        let public_b64 = base64::engine::general_purpose::STANDARD
            .encode(signing_key.verifying_key().to_bytes());
        (signing_key, public_b64)
    }

    #[test]
    fn manifest_bytes_match_schema_and_signature_verifies() {
        let (signing_key, public_b64) = ephemeral_key();
        let bytes = build_manifest_bytes(
            "0.2.0",
            "v0.2.0",
            "RusTidal-Setup-0.2.0.exe",
            1234,
            &"a".repeat(64),
            DEFAULT_REPO,
            "2026-12-24T00:00:00Z",
        )
        .unwrap();
        let manifest: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(manifest["version"], "0.2.0");
        assert_eq!(manifest["tag"], "v0.2.0");
        assert_eq!(manifest["published_at"], "2026-12-24T00:00:00Z");
        assert_eq!(
            manifest["notes_url"],
            "https://github.com/MaxiGP0/RusTidal-desktop/releases/tag/v0.2.0"
        );
        assert_eq!(
            manifest["windows_installer"]["url"],
            "https://github.com/MaxiGP0/RusTidal-desktop/releases/download/v0.2.0/RusTidal-Setup-0.2.0.exe"
        );
        assert_eq!(manifest["windows_installer"]["size"], 1234);
        assert_eq!(manifest["windows_installer"]["sha256"], "a".repeat(64));

        let loaded = load_signing_key(
            &base64::engine::general_purpose::STANDARD.encode([7u8; 32]),
            &public_b64,
        )
        .unwrap();
        let signature_b64 = sign_manifest(&loaded, &bytes).unwrap();
        let signature_bytes = base64::engine::general_purpose::STANDARD
            .decode(signature_b64)
            .unwrap();
        let signature_array: [u8; 64] = signature_bytes.try_into().unwrap();
        let signature = ed25519_dalek::Signature::from_bytes(&signature_array);
        signing_key
            .verifying_key()
            .verify_strict(&bytes, &signature)
            .unwrap();
    }

    #[test]
    fn validation_rejects_bad_version_tag_name_and_key() {
        let (_, public_b64) = ephemeral_key();
        let err = build_manifest_bytes(
            "0.2",
            "v0.2",
            "RusTidal-Setup-0.2.exe",
            1,
            &"a".repeat(64),
            DEFAULT_REPO,
            "2026-12-24T00:00:00Z",
        )
        .unwrap_err();
        assert!(err.contains("X.Y.Z"), "{err}");
        assert!(
            build_manifest_bytes(
                "0.2.0",
                "v0.3.0",
                "RusTidal-Setup-0.2.0.exe",
                1,
                &"a".repeat(64),
                DEFAULT_REPO,
                "2026-12-24T00:00:00Z",
            )
            .is_err()
        );
        assert!(
            build_manifest_bytes(
                "0.2.0",
                "v0.2.0",
                "../evil.exe",
                1,
                &"a".repeat(64),
                DEFAULT_REPO,
                "2026-12-24T00:00:00Z",
            )
            .is_err()
        );
        let other_public = base64::engine::general_purpose::STANDARD.encode([8u8; 32]);
        assert!(load_signing_key("", &public_b64).is_err());
        assert!(load_signing_key("not-base64", &public_b64).is_err());
        assert!(load_signing_key("AAAA", &public_b64).is_err());
        let seed = base64::engine::general_purpose::STANDARD.encode([7u8; 32]);
        assert!(load_signing_key(&seed, &other_public).is_err());
        let signing_key = SigningKey::from_bytes(&[9u8; 32]);
        assert!(sign_manifest(&signing_key, b"x").is_ok());
    }

    #[test]
    fn sha256_file_hashes_exact_bytes() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("installer.exe");
        std::fs::write(&path, b"abc").unwrap();
        let (size, digest) = sha256_file(&path).unwrap();
        assert_eq!(size, 3);
        assert_eq!(
            digest,
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        let empty = dir.path().join("empty.exe");
        std::fs::write(&empty, b"").unwrap();
        assert!(sha256_file(&empty).is_err());
    }
}
