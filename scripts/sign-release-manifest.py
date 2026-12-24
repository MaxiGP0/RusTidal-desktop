#!/usr/bin/env python3
"""Build and Ed25519-sign the auto-update manifest for a GitHub release.

Usage:
    UPDATER_SIGNING_KEY=<base64 32-byte Ed25519 seed> \
        python scripts/sign-release-manifest.py \
        --installer dist/RusTidal-Setup-1.0.0.exe \
        --version 1.0.0 \
        --tag v1.0.0 \
        --out-dir dist/release-assets

Outputs latest.json (exact bytes covered by the signature) and
latest.json.sig (base64 Ed25519 signature over those exact manifest bytes).
The private key is read only from the environment and is never printed.
"""
from __future__ import annotations

import argparse
import base64
import binascii
import datetime as dt
import hashlib
import json
import os
import re
import sys
from pathlib import Path

from cryptography.hazmat.primitives import serialization
from cryptography.hazmat.primitives.asymmetric.ed25519 import Ed25519PrivateKey

EXPECTED_PUBLIC_KEY_B64 = "dqM7Lzrqa3cMdKo+zWLXDLFt8U5vhFqDDHjgIIstpMI="
VERSION_RE = re.compile(r"^\d+\.\d+\.\d+$")
MAX_INSTALLER_BYTES = 300 * 1024 * 1024


def fail(message: str) -> None:
    print(f"error: {message}", file=sys.stderr)
    raise SystemExit(1)


def parse_args() -> argparse.Namespace:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--installer", required=True, type=Path)
    parser.add_argument("--version", required=True)
    parser.add_argument("--tag", required=True)
    parser.add_argument("--repo", default="MaxiGP0/RusTidal-desktop")
    parser.add_argument("--out-dir", required=True, type=Path)
    return parser.parse_args()


def main() -> int:
    args = parse_args()
    version = args.version
    if not VERSION_RE.match(version):
        fail(f"version must be X.Y.Z, got {version!r}")
    if args.tag != f"v{version}":
        fail(f"tag {args.tag!r} must equal 'v{version}'")

    installer = args.installer.resolve()
    if not installer.is_file():
        fail(f"installer not found: {installer}")
    size = installer.stat().st_size
    if size <= 0 or size > MAX_INSTALLER_BYTES:
        fail(f"installer size {size} is outside 1..{MAX_INSTALLER_BYTES} bytes")
    digest = hashlib.sha256()
    with installer.open("rb") as handle:
        for chunk in iter(lambda: handle.read(1024 * 1024), b""):
            digest.update(chunk)
    sha256 = digest.hexdigest()

    secret = os.environ.get("UPDATER_SIGNING_KEY", "").strip()
    if not secret:
        fail("UPDATER_SIGNING_KEY is not set")
    try:
        seed = base64.b64decode(secret, validate=True)
    except (binascii.Error, ValueError):
        fail("UPDATER_SIGNING_KEY is not valid base64")
    if len(seed) != 32:
        fail(f"UPDATER_SIGNING_KEY must decode to 32 bytes, got {len(seed)}")

    private_key = Ed25519PrivateKey.from_private_bytes(seed)
    public_raw = private_key.public_key().public_bytes(
        serialization.Encoding.Raw, serialization.PublicFormat.Raw
    )
    public_b64 = base64.b64encode(public_raw).decode("ascii")
    if public_b64 != EXPECTED_PUBLIC_KEY_B64:
        fail("UPDATER_SIGNING_KEY does not match the updater's embedded public key")

    repo = args.repo
    manifest = {
        "version": version,
        "tag": args.tag,
        "published_at": dt.datetime.now(dt.timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ"),
        "notes_url": f"https://github.com/{repo}/releases/tag/{args.tag}",
        "windows_installer": {
            "url": f"https://github.com/{repo}/releases/download/{args.tag}/{installer.name}",
            "sha256": sha256,
            "size": size,
        },
    }
    manifest_bytes = (json.dumps(manifest, indent=2) + "\n").encode("utf-8")
    if len(manifest_bytes) > 64 * 1024:
        fail("manifest exceeds 64 KiB")

    signature = private_key.sign(manifest_bytes)
    private_key.public_key().verify(signature, manifest_bytes)

    out_dir = args.out_dir.resolve()
    out_dir.mkdir(parents=True, exist_ok=True)
    manifest_path = out_dir / "latest.json"
    signature_path = out_dir / "latest.json.sig"
    manifest_path.write_bytes(manifest_bytes)
    signature_path.write_bytes(base64.b64encode(signature))

    print(f"manifest: {manifest_path} ({len(manifest_bytes)} bytes)")
    print(f"signature: {signature_path} ({len(signature)} bytes Ed25519, base64)")
    print(f"installer: {installer.name} size={size} sha256={sha256}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
