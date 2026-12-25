#!/usr/bin/env python3
"""Generate THIRD_PARTY_LICENSES.txt from Cargo metadata and local crate packages.

The output contains the copyright/license notices shipped in the Cargo packages
that make up the release binary (runtime and build dependencies for the selected
target; default x86_64-pc-windows-gnu, the Windows release), with identical
license texts deduplicated. Packages that do not ship a license file fall back to
the canonical SPDX text stored in scripts/third_party_canonical_licenses.json.

Usage (from any directory):
    python scripts/generate_third_party_licenses.py [--check]
    python scripts/generate_third_party_licenses.py --target x86_64-unknown-linux-gnu \
        --output dist/THIRD_PARTY_LICENSES.txt

--check regenerates in memory and exits 1 if the output file differs.
"""
from __future__ import annotations

import argparse
import json
import os
import re
import subprocess
import sys
from pathlib import Path

TARGET = "x86_64-pc-windows-gnu"
OUTPUT_NAME = "THIRD_PARTY_LICENSES.txt"
CANONICAL_NAME = "third_party_canonical_licenses.json"
MAX_LICENSE_FILE_BYTES = 512 * 1024
CODE_EXTENSIONS = {
    ".rs", ".py", ".sh", ".ps1", ".toml", ".json", ".c", ".h", ".cc", ".cpp",
    ".go", ".js", ".ts", ".java", ".rb", ".pl", ".bat", ".cmd", ".yml", ".yaml",
    ".html", ".css", ".xml", ".lock",
}
LICENSE_NAME_RE = re.compile(
    r"^(licen[cs]e|copying|notice|copyright|unlicense|ofl|ufl)", re.IGNORECASE
)
TEXT_SUFFIXES = {"", ".txt", ".md", ".license"}
SPDX_OPERATORS = {"AND", "OR", "WITH"}


def repo_root() -> Path:
    return Path(__file__).resolve().parent.parent


def run_cargo_metadata(repo: Path, target: str) -> dict:
    base = ["cargo", "metadata", "--format-version", "1", "--filter-platform", target]
    last_error = ""
    # Prefer --offline when every required package is already cached; fall back
    # to an online metadata call if something is missing.
    for extra in (["--offline"], []):
        try:
            proc = subprocess.run(
                base + extra,
                cwd=str(repo),
                stdout=subprocess.PIPE,
                stderr=subprocess.PIPE,
                check=False,
            )
        except FileNotFoundError:
            raise SystemExit(
                "cargo was not found in PATH. Run scripts/setup-toolchain.ps1 first."
            )
        if proc.returncode == 0:
            return json.loads(proc.stdout.decode("utf-8"))
        last_error = proc.stderr.decode("utf-8", "replace")
    raise SystemExit(
        "cargo metadata failed. Check the toolchain and network access:\n" + last_error
    )


def collect_packages(meta: dict) -> list[dict]:
    packages = {pkg["id"]: pkg for pkg in meta["packages"]}
    nodes = {node["id"]: node for node in meta["resolve"]["nodes"]}
    members = set(meta["workspace_members"])

    # Traverse runtime (kind None) and build dependencies; skip dev-dependencies
    # (test-only crates such as wiremock/tempfile are not distributed).
    seen: set[str] = set()
    stack = list(members)
    while stack:
        package_id = stack.pop()
        if package_id in seen:
            continue
        seen.add(package_id)
        node = nodes.get(package_id)
        if node is None:
            continue
        for dep in node.get("deps", []):
            kinds = dep.get("dep_kinds") or [{"kind": None}]
            for dep_kind in kinds:
                if dep_kind.get("kind") == "dev":
                    continue
                stack.append(dep["pkg"])

    selected = [
        pkg
        for package_id, pkg in packages.items()
        if package_id in seen and package_id not in members
    ]
    selected.sort(key=lambda p: (p["name"].lower(), p["name"], p["version"]))
    return selected


def read_license_text(path: Path) -> str:
    data = path.read_bytes()
    text = None
    for encoding in ("utf-8-sig", "cp1252", "latin-1"):
        try:
            text = data.decode(encoding)
            break
        except UnicodeDecodeError:
            continue
    if text is None:  # pragma: no cover - latin-1 never fails
        text = data.decode("latin-1", "replace")
    text = text.replace("\r\n", "\n").replace("\r", "\n")
    text = "\n".join(line.rstrip() for line in text.split("\n")).strip("\n") + "\n"
    return text


def find_license_files(package_dir: Path) -> list[Path]:
    """Return license/notice files shipped in a crate package, sorted."""
    found: dict[str, Path] = {}

    def consider(path: Path) -> None:
        if not path.is_file():
            return
        if path.stat().st_size <= 0 or path.stat().st_size > MAX_LICENSE_FILE_BYTES:
            return
        rel = path.relative_to(package_dir).as_posix()
        found[rel] = path

    for entry in sorted(package_dir.iterdir()):
        if not entry.is_file():
            continue
        lower = entry.name.lower()
        suffix = entry.suffix.lower()
        if suffix in CODE_EXTENSIONS:
            continue
        if LICENSE_NAME_RE.match(lower):
            consider(entry)

    for root, dirs, files in os.walk(package_dir):
        root_path = Path(root)
        rel_dir = root_path.relative_to(package_dir)
        depth = 0 if rel_dir == Path(".") else len(rel_dir.parts)
        if depth >= 3:
            dirs[:] = []
        else:
            dirs[:] = [
                d for d in dirs
                if d not in {".git", "target", "__pycache__", "node_modules"}
            ]
        if depth == 0:
            continue  # top-level already handled above
        parent_name = root_path.name.lower()
        for name in files:
            lower = name.lower()
            suffix = Path(name).suffix.lower()
            if suffix in CODE_EXTENSIONS:
                continue
            if LICENSE_NAME_RE.match(lower) and (suffix in TEXT_SUFFIXES or suffix.lstrip(".").isalpha()):
                consider(root_path / name)
            elif parent_name in {"fonts", "font", "licenses", "licences"} and suffix in {".txt", ".md"}:
                consider(root_path / name)
    return [found[key] for key in sorted(found)]


def label_from_filename(name: str) -> str | None:
    lower = name.lower()
    if "apache" in lower:
        return "Apache-2.0"
    if "unlicense" in lower:
        return "Unlicense"
    if "0bsd" in lower:
        return "0BSD"
    if "unicode" in lower:
        return "Unicode-3.0"
    if "boost" in lower or "bsl" in lower:
        return "BSL-1.0"
    if "zlib" in lower:
        return "Zlib"
    if "bsd" in lower:
        return "BSD"
    if "isc" in lower:
        return "ISC"
    if "ofl" in lower:
        return "OFL-1.1"
    if "ufl" in lower:
        return "Ubuntu-font-1.0"
    if "lgpl" in lower:
        return "LGPL"
    if "gpl" in lower:
        return "GPL"
    if "mpl" in lower:
        return "MPL-2.0"
    if "cc0" in lower:
        return "CC0-1.0"
    if "mit" in lower:
        return "MIT"
    return None


def label_from_content(text: str, filename_label: str | None) -> str | None:
    """Best-effort SPDX label for generic file names such as LICENSE/COPYING."""
    if filename_label:
        return filename_label
    head = text[:2000].lower()
    # Explicit license titles / SPDX identifiers come before the generic MIT
    # permission sentence, which Boost and Unicode V3 texts also contain.
    if "apache license" in head and "version 2.0" in head:
        return "Apache-2.0"
    if (
        "boost software license" in head
        or "bsl-1.0" in head
        or "boost license" in head
    ):
        return "BSL-1.0"
    if (
        "unicode license v3" in head
        or "unicode, inc. license" in head
        or "unicode-3.0" in head
    ):
        return "Unicode-3.0"
    if "mit license" in head or "permission is hereby granted, free of charge" in head:
        return "MIT"
    if (
        "permission to use, copy, modify, and/or distribute this software" in head
        or "permission to use, copy, modify, and distribute this software" in head
    ):
        return "ISC"
    if "redistribution and use in source and binary forms" in head:
        if "neither the name" in head or "may be used to endorse" in head:
            return "BSD-3-Clause"
        return "BSD-2-Clause"
    if "gnu lesser general public license" in head:
        return "LGPL"
    if "gnu general public license" in head:
        return "GPL"
    if "mozilla public license" in head:
        return "MPL-2.0"
    if "sil open font license" in head:
        return "OFL-1.1"
    if "ubuntu font licence" in head or "ubuntu font license" in head:
        return "Ubuntu-font-1.0"
    if "this software is provided 'as-is'" in head or "zlib license" in head:
        return "Zlib"
    if "creative commons" in head and "cc0" in head:
        return "CC0-1.0"
    return None


def spdx_ids(expression: str) -> list[str]:
    ids: list[str] = []
    for token in re.findall(r"[A-Za-z0-9][A-Za-z0-9.+-]*", expression or ""):
        if token in SPDX_OPERATORS:
            continue
        if token not in ids:
            ids.append(token)
    return ids


class TextRegistry:
    def __init__(self, canonical: dict[str, str]):
        self.canonical = canonical
        self.by_text: dict[str, dict] = {}
        self.order: list[str] = []

    def register(self, text: str, label: str | None) -> str:
        key = text
        if key not in self.by_text:
            text_id = f"T{len(self.order) + 1:04d}"
            self.by_text[key] = {"id": text_id, "text": text, "labels": []}
            self.order.append(key)
        entry = self.by_text[key]
        if label and label not in entry["labels"]:
            entry["labels"].append(label)
        return entry["id"]

    def canonical_text(self, spdx: str) -> str:
        if spdx not in self.canonical:
            raise SystemExit(
                f"Missing canonical license text for SPDX id '{spdx}'. "
                f"Add it to scripts/{CANONICAL_NAME} from the SPDX license list."
            )
        text = self.canonical[spdx].replace("\r\n", "\n").replace("\r", "\n")
        return "\n".join(line.rstrip() for line in text.split("\n")).strip("\n") + "\n"

    def render_label(self, entry: dict) -> str:
        labels = entry["labels"]
        for label in labels:
            if label and label not in {"License", "License text"}:
                return label
        return labels[0] if labels else "License text"


def build_document(repo: Path, target: str = TARGET) -> tuple[str, dict]:
    meta = run_cargo_metadata(repo, target)
    canonical_path = repo / "scripts" / CANONICAL_NAME
    canonical = json.loads(canonical_path.read_text(encoding="utf-8"))
    registry = TextRegistry(canonical)
    packages = collect_packages(meta)
    package_entries: list[dict] = []
    missing_dirs: list[str] = []
    no_file_fallbacks: list[str] = []

    for pkg in packages:
        manifest = Path(pkg["manifest_path"])
        package_dir = manifest.parent
        if not package_dir.is_dir():
            missing_dirs.append(f"{pkg['name']} {pkg['version']} ({package_dir})")
            continue
        license_expr = pkg.get("license") or pkg.get("license_file") or "UNKNOWN"
        refs: list[tuple[str, str, bool]] = []  # (text_id, label, canonical_fallback)
        files = find_license_files(package_dir)
        if files:
            for path in files:
                rel = path.relative_to(package_dir).as_posix()
                text = read_license_text(path)
                label = label_from_content(text, label_from_filename(path.name))
                text_id = registry.register(text, label)
                refs.append((text_id, rel, False))
        else:
            ids = spdx_ids(license_expr)
            if not ids:
                raise SystemExit(
                    f"Cannot determine license ids for {pkg['name']} {pkg['version']}: {license_expr!r}"
                )
            no_file_fallbacks.append(f"{pkg['name']} {pkg['version']} ({', '.join(ids)})")
            for spdx in ids:
                text = registry.canonical_text(spdx)
                text_id = registry.register(text, spdx)
                refs.append((text_id, f"{spdx} canonical text", True))
        package_entries.append(
            {
                "name": pkg["name"],
                "version": pkg["version"],
                "license": license_expr,
                "authors": pkg.get("authors") or [],
                "repository": pkg.get("repository") or pkg.get("homepage") or "",
                "refs": refs,
            }
        )

    if missing_dirs:
        raise SystemExit(
            "Some crate sources are not downloaded; run `cargo fetch --target "
            + target
            + "` while online and retry:\n  "
            + "\n  ".join(missing_dirs)
        )

    app_version = next(
        (
            str(pkg.get("version") or "")
            for pkg in meta["packages"]
            if pkg.get("name") == "tidal-desktop"
        ),
        "",
    )
    binary_name = "tidal-desktop.exe" if "windows" in target else "tidal-desktop"
    lines: list[str] = []
    lines.extend(
        [
            "THIRD-PARTY LICENSES AND NOTICES",
            "================================",
            "",
            f"RusTidal / Tidal Desktop (tidal-desktop {app_version})",
            "",
            "This file contains the copyright, attribution and license notices of the",
            f"third-party Rust crates used to build {binary_name}: direct and transitive",
            f"runtime and build dependencies for {target}, as resolved by Cargo.lock and",
            "reported by `cargo metadata` at generation time.",
            "",
            f"Packages: {len(package_entries)}",
            f"Unique license/notice texts: {len(registry.order)}",
            "",
            "Dev-only dependencies (wiremock, tempfile and their transitive dependencies)",
            "are not distributed with the application and are not listed here. See",
            "THIRD_PARTY_NOTICES.md for the project-level summary and for components that",
            "are not Rust crates (Riptide, tidalapi/tiddl credits, Inter font, mpv).",
            "",
            "Texts are deduplicated: each package lists the IDs of the license texts that",
            "apply to it, and the complete texts follow in the LICENSE TEXTS section.",
            "Packages that do not ship a license file in their crate package reference the",
            "canonical SPDX text for every SPDX identifier in their license expression.",
            "",
            "Generated by scripts/generate_third_party_licenses.py. Do not edit by hand.",
            "",
            "================================================================================",
            "PACKAGE NOTICES",
            "================================================================================",
            "",
        ]
    )

    for entry in package_entries:
        lines.append("-" * 80)
        lines.append(f"Package: {entry['name']} {entry['version']}")
        lines.append(f"License: {entry['license']}")
        if entry["authors"]:
            lines.append("Authors: " + "; ".join(entry["authors"]))
        if entry["repository"]:
            lines.append(f"Repository: {entry['repository']}")
        refs = []
        for text_id, source, canonical_fallback in entry["refs"]:
            suffix = " [canonical SPDX text; package ships no license file]" if canonical_fallback else ""
            refs.append(f"{text_id} ({source}{suffix})")
        lines.append("License texts: " + ", ".join(refs))
        lines.append("")

    lines.extend(
        [
            "================================================================================",
            "LICENSE TEXTS",
            "================================================================================",
            "",
        ]
    )

    for key in registry.order:
        entry = registry.by_text[key]
        lines.append("=" * 80)
        lines.append(f"[{entry['id']}] {registry.render_label(entry)}")
        lines.append("=" * 80)
        lines.append("")
        lines.append(entry["text"].rstrip("\n"))
        lines.append("")

    document = "\n".join(lines).rstrip("\n") + "\n"
    stats = {
        "packages": len(package_entries),
        "texts": len(registry.order),
        "fallback_packages": len(no_file_fallbacks),
        "fallbacks": no_file_fallbacks,
        "bytes": len(document.encode("utf-8")),
    }
    return document, stats


def shell_arg(value: str) -> str:
    if re.fullmatch(r"[A-Za-z0-9_./:@%+=,-]+", value):
        return value
    return '"' + value.replace('"', '\\"') + '"'


def regeneration_command(target: str, output: str) -> str:
    parts = ["python", "scripts/generate_third_party_licenses.py"]
    if target != TARGET:
        parts.extend(["--target", target])
    if output != OUTPUT_NAME:
        parts.extend(["--output", output])
    return " ".join(shell_arg(part) for part in parts)


def main(argv: list[str]) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--check",
        action="store_true",
        help="verify that the output file matches the current Cargo dependencies",
    )
    parser.add_argument(
        "--target",
        default=TARGET,
        help=f"Cargo target triple passed to cargo metadata (default: {TARGET})",
    )
    parser.add_argument(
        "--output",
        default=OUTPUT_NAME,
        help=f"output file, absolute or relative to the repository root (default: {OUTPUT_NAME})",
    )
    args = parser.parse_args(argv)
    repo = repo_root()
    output_path = Path(args.output)
    if not output_path.is_absolute():
        output_path = repo / output_path
    recovery = regeneration_command(args.target, args.output)
    document, stats = build_document(repo, args.target)
    print(
        f"Packages: {stats['packages']}; unique license texts: {stats['texts']}; "
        f"canonical-fallback packages: {stats['fallback_packages']}; "
        f"size: {stats['bytes']} bytes"
    )
    if args.check:
        if not output_path.is_file():
            print(f"{output_path} is missing; run {recovery}", file=sys.stderr)
            return 1
        current = output_path.read_text(encoding="utf-8")
        if current != document:
            print(
                f"{output_path} is out of date; run {recovery}",
                file=sys.stderr,
            )
            return 1
        print(f"{output_path} is up to date")
        return 0
    output_path.parent.mkdir(parents=True, exist_ok=True)
    with output_path.open("w", encoding="utf-8", newline="\n") as handle:
        handle.write(document)
    print(f"Wrote {output_path}")
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
