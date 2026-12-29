#!/usr/bin/env python3
"""Validate a thin arm64 macOS executable and package it for cargo-dist."""

import hashlib
import json
import mmap
import struct
import sys
import tarfile
from pathlib import Path, PurePosixPath

TARGET = "aarch64-apple-darwin"
ROOT = f"homeboy-{TARGET}"
ARCHIVE = f"{ROOT}.tar.xz"
DOCUMENTS = {"CHANGELOG.md": "changelog", "LICENSE": "license", "README.md": "readme"}
# LC_LOAD_DYLIB, LC_LOAD_WEAK_DYLIB, LC_REEXPORT_DYLIB,
# LC_LAZY_LOAD_DYLIB, LC_LOAD_UPWARD_DYLIB (ignoring LC_REQ_DYLD).
DYLIB_COMMANDS = {0xC, 0x18, 0x1F, 0x20, 0x23}


def inspect_macho(binary):
    with binary.open("rb") as source, mmap.mmap(source.fileno(), 0, access=mmap.ACCESS_READ) as data:
        if len(data) < 32 or struct.unpack_from("<II4xI", data) != (0xFEEDFACF, 0x100000C, 2):
            raise ValueError("expected a thin Mach-O arm64 executable")
        count, size = struct.unpack_from("<II", data, 16)
        end = 32 + size
        offset = 32
        signed = False
        linkage = {"system": [], "frameworks": []}
        if end > len(data):
            raise ValueError("truncated Mach-O load commands")
        for _ in range(count):
            if offset + 8 > end:
                raise ValueError("truncated Mach-O load command")
            command, size = struct.unpack_from("<II", data, offset)
            if size < 8 or size % 8 or offset + size > end:
                raise ValueError("invalid Mach-O load command size")
            if command == 0x1D:  # LC_CODE_SIGNATURE
                if size != 16:
                    raise ValueError("invalid Mach-O code signature command")
                start, length = struct.unpack_from("<II", data, offset + 8)
                if start < end or length < 12 or start + length > len(data):
                    raise ValueError("invalid Mach-O code signature bounds")
                magic, blob_length, entries = struct.unpack_from(">III", data, start)
                if magic != 0xFADE0CC0 or not entries or not 12 + entries * 8 <= blob_length <= length:
                    raise ValueError("invalid Mach-O embedded code signature")
                signed = True
            if command & 0x7FFFFFFF in DYLIB_COMMANDS:
                if size < 24:
                    raise ValueError("invalid Mach-O dylib command")
                name_offset, = struct.unpack_from("<I", data, offset + 8)
                stop = data.find(b"\0", offset + name_offset, offset + size)
                if name_offset < 24 or stop < 0:
                    raise ValueError("invalid Mach-O dylib name")
                name = data[offset + name_offset:stop].decode("utf-8")
                path = PurePosixPath(name)
                if ".." in path.parts or not name.startswith(("/usr/lib/", "/System/Library/")):
                    raise ValueError(f"non-system dylib: {name}")
                kind = "system" if name.startswith("/usr/lib/") else "frameworks"
                linkage[kind].append({"path": name, "package_manager": None})
            offset += size
        if offset != end:
            raise ValueError("Mach-O load command size mismatch")
        if not signed:
            raise ValueError("Mach-O code signature is missing")
        return linkage


def package(binary, out, cargo_version):
    linkage = inspect_macho(binary)
    out.mkdir(parents=True, exist_ok=True)
    with tarfile.open(out / ARCHIVE, "w:xz") as archive:
        directory = tarfile.TarInfo(ROOT)
        directory.type = tarfile.DIRTYPE
        directory.mode = 0o755
        archive.addfile(directory)
        for source, name, mode in (
            (binary, "homeboy", 0o755),
            *((Path(name), name, 0o644) for name in DOCUMENTS),
        ):
            info = archive.gettarinfo(str(source), f"{ROOT}/{name}")
            info.mode = mode
            with source.open("rb") as contents:
                archive.addfile(info, contents)

    sha256 = hashlib.sha256()
    with (out / ARCHIVE).open("rb") as contents:
        for chunk in iter(lambda: contents.read(1024 * 1024), b""):
            sha256.update(chunk)
    digest = sha256.hexdigest()
    sidecar = f"{ARCHIVE}.sha256"
    (out / sidecar).write_text(f"{digest} *{ARCHIVE}\n", encoding="ascii")

    # dist 0.31 loads local manifests before constructing its own plan and
    # preserves the first artifact's metadata. Supply both artifact entries
    # in the same shape as dist, without importing any release or CI settings.
    asset = f"{ROOT}-exe-homeboy"
    system = f"build:local:{TARGET}"
    manifest = {
        "artifacts": {
            ARCHIVE: {
                "name": ARCHIVE, "kind": "executable-zip", "target_triples": [TARGET],
                "checksum": sidecar, "checksums": {"sha256": digest},
                "assets": [
                    *({"name": name, "path": name, "kind": kind} for name, kind in DOCUMENTS.items()),
                    {"id": asset, "name": "homeboy", "path": "homeboy", "kind": "executable"},
                ],
            },
            sidecar: {"name": sidecar, "kind": "checksum", "target_triples": [TARGET]},
        },
        "assets": {asset: {
            "id": asset, "name": "homeboy", "system": system,
            "target_triples": [TARGET], "linkage": linkage,
        }},
        "systems": {system: {
            "id": system, "cargo_version_line": cargo_version,
            "build_environment": {"linux": {}},
        }},
    }
    (out / f"{TARGET}-dist-manifest.json").write_text(json.dumps(manifest, indent=2) + "\n", encoding="utf-8")


if __name__ == "__main__":
    try:
        package(Path(sys.argv[1]), Path(sys.argv[2]), sys.argv[3])
    except (OSError, ValueError) as error:
        sys.exit(f"{sys.argv[1]}: {error}")
