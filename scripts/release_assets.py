#!/usr/bin/env python3
"""Package rpi-live-compact release artifacts and generate rpi-extension.json."""

from __future__ import annotations

import argparse
import hashlib
import json
import re
import sys
import tarfile
import zipfile
from pathlib import Path


def sha256_file(path: Path) -> str:
    digest = hashlib.sha256()
    with path.open("rb") as handle:
        for chunk in iter(lambda: handle.read(1024 * 1024), b""):
            digest.update(chunk)
    return digest.hexdigest()


def archive_format_for(target: str) -> str:
    return "zip" if "windows" in target else "tar.gz"


def package_command(args: argparse.Namespace) -> int:
    library = Path(args.library).resolve()
    if not library.is_file():
        print(f"library not found: {library}", file=sys.stderr)
        return 1

    archive_format = args.format or archive_format_for(args.target)
    suffix = "zip" if archive_format == "zip" else "tar.gz"
    archive_name = f"{args.name}-{args.version}-{args.target}.{suffix}"
    outdir = Path(args.outdir)
    outdir.mkdir(parents=True, exist_ok=True)
    archive_path = outdir / archive_name

    if archive_path.exists():
        archive_path.unlink()

    if archive_format == "zip":
        with zipfile.ZipFile(archive_path, "w", zipfile.ZIP_DEFLATED) as archive:
            archive.write(library, arcname=library.name)
    elif archive_format == "tar.gz":
        with tarfile.open(archive_path, "w:gz") as archive:
            archive.add(library, arcname=library.name)
    else:
        print(f"unsupported format: {archive_format}", file=sys.stderr)
        return 1

    metadata = {
        "target": args.target,
        "archive": archive_name,
        "format": archive_format,
        "size": archive_path.stat().st_size,
        "sha256": sha256_file(archive_path),
        "library": {
            "path": library.name,
            "sha256": sha256_file(library),
        },
    }
    meta_path = outdir / f"{args.target}.json"
    meta_path.write_text(json.dumps(metadata, indent=2, sort_keys=True) + "\n", encoding="utf-8")
    print(f"packaged {args.target}: {archive_path} ({metadata['size']} bytes)")
    return 0


def manifest_command(args: argparse.Namespace) -> int:
    repository = args.repository.rstrip("/")
    if not re.fullmatch(r"https://github\.com/[^/]+/[^/]+", repository):
        print(f"invalid GitHub repository URL: {args.repository}", file=sys.stderr)
        return 1
    if not re.fullmatch(r"[0-9a-f]{40}", args.commit):
        print("--commit must be a 40-character lowercase Git SHA", file=sys.stderr)
        return 1
    if args.tag != f"{args.name}-v{args.version}":
        print(f"tag {args.tag!r} does not match {args.name}-v{args.version}", file=sys.stderr)
        return 1

    dist = Path(args.dist)
    if not dist.is_dir():
        print(f"dist directory not found: {dist}", file=sys.stderr)
        return 1

    targets: dict[str, dict] = {}
    for meta_path in sorted(dist.glob("*.json")):
        if meta_path.name == "rpi-extension.json":
            continue
        meta = json.loads(meta_path.read_text(encoding="utf-8"))
        target = meta.get("target")
        if not isinstance(target, str) or target in targets:
            print(f"invalid or duplicate target metadata: {meta_path}", file=sys.stderr)
            return 1
        archive_path = dist / meta["archive"]
        if not archive_path.is_file():
            print(f"archive missing for {target}: {archive_path}", file=sys.stderr)
            return 1
        if archive_path.stat().st_size != meta["size"] or sha256_file(archive_path) != meta["sha256"]:
            print(f"archive checksum mismatch for {target}", file=sys.stderr)
            return 1
        targets[target] = {
            "url": f"{repository}/releases/download/{args.tag}/{meta['archive']}",
            "format": meta["format"],
            "size": meta["size"],
            "sha256": meta["sha256"],
            "library": {
                "path": meta["library"]["path"],
                "sha256": meta["library"]["sha256"],
            },
        }

    if not targets:
        print(f"no target metadata found in {dist}", file=sys.stderr)
        return 1

    manifest = {
        "schema_version": 1,
        "name": args.name,
        "version": args.version,
        "repository": repository,
        "tag": args.tag,
        "source_commit": args.commit,
        "sdk": {
            "version": args.sdk_version,
            "plugin_abi": args.plugin_abi,
        },
        "targets": targets,
    }
    output = Path(args.output) if args.output else dist / "rpi-extension.json"
    output.write_text(json.dumps(manifest, indent=2, sort_keys=True) + "\n", encoding="utf-8")
    print(f"wrote manifest {output} with {len(targets)} target(s)")
    return 0


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    subparsers = parser.add_subparsers(dest="command", required=True)

    package = subparsers.add_parser("package", help="create a flat per-target archive and metadata")
    package.add_argument("--library", required=True)
    package.add_argument("--target", required=True)
    package.add_argument("--name", required=True)
    package.add_argument("--version", required=True)
    package.add_argument("--outdir", default="dist")
    package.add_argument("--format", choices=["zip", "tar.gz"])
    package.set_defaults(func=package_command)

    manifest = subparsers.add_parser("manifest", help="merge target metadata into rpi-extension.json")
    manifest.add_argument("--dist", default="dist")
    manifest.add_argument("--name", required=True)
    manifest.add_argument("--version", required=True)
    manifest.add_argument("--repository", required=True)
    manifest.add_argument("--tag", required=True)
    manifest.add_argument("--commit", required=True)
    manifest.add_argument("--sdk-version", required=True)
    manifest.add_argument("--plugin-abi", required=True, type=int)
    manifest.add_argument("--output")
    manifest.set_defaults(func=manifest_command)

    args = parser.parse_args()
    return args.func(args)


if __name__ == "__main__":
    raise SystemExit(main())
