#!/usr/bin/env python3
# SPDX-License-Identifier: MIT
"""Private local package notice export. Never operates on installed files."""
from __future__ import annotations

import argparse
import gzip
import hashlib
import json
import os
from pathlib import Path
import re
import stat
import tempfile


def digest(data: bytes) -> str:
    return hashlib.sha256(data).hexdigest()



def sync_directory(path: Path) -> None:
    fd = os.open(path, os.O_RDONLY | os.O_DIRECTORY)
    try:
        os.fsync(fd)
    finally:
        os.close(fd)


def ensure_directory(path: Path) -> None:
    if not path.exists():
        ensure_directory(path.parent)
        try:
            path.mkdir()
        except FileExistsError:
            pass
        sync_directory(path.parent)
    if not path.is_dir() or path != path.resolve():
        raise ValueError("Local notice store requires physical directories")

def atomic_record(path: Path, data: bytes) -> None:
    """Publish immutable bytes without overwriting another package's record."""
    ensure_directory(path.parent)
    if not path.exists():
        with tempfile.NamedTemporaryFile(dir=path.parent, prefix=".notice-", delete=False) as stream:
            temporary = Path(stream.name)
            try:
                stream.write(data)
                stream.flush()
                os.fsync(stream.fileno())
                try:
                    os.link(temporary, path)
                except FileExistsError:
                    pass
                sync_directory(path.parent)
            finally:
                temporary.unlink()
    if path.is_symlink() or not path.is_file() or path.read_bytes() != data:
        raise ValueError(f"Local notice record differs: {path.name}")


def local_notice_export(stage_root: Path, notice_root: Path, external: Path, package: str,
                        *, disposable_roots: tuple[Path, ...] = ()) -> str:
    """Store exact staged notice bytes, verify, then retire only these owned files.

    Returns the record path relative to the explicitly configured durable store.
    No call may name the installed system root or any path within the staging
    directory as the external store.
    """
    stage = stage_root.resolve(strict=True)
    notices = notice_root.resolve(strict=True)
    if (stage_root.absolute() != stage or notice_root.absolute() != notices or stage == Path("/")
            or not stage.is_dir() or not notices.is_dir() or notices == stage or not notices.is_relative_to(stage)):
        raise ValueError("Local notices require an owned package staging directory")
    if not external.is_absolute():
        raise ValueError("MY_LOCAL_NOTICE_DIR must be an absolute durable directory")
    store = external.resolve()
    if (external != store or store == Path("/") or store.is_relative_to(stage)
            or any(store.is_relative_to(p.resolve()) for p in (*disposable_roots, Path("/tmp"), Path("/dev/shm"), Path("/run")))):
        raise ValueError("Local notice store must be durable and separate from package staging")
    if re.fullmatch(r"[A-Za-z0-9][A-Za-z0-9._+%-]*", package) is None or package in {".", ".."}:
        raise ValueError("Invalid local notice package identity")
    ensure_directory(store)
    sources = []
    for path in sorted(notices.rglob("*")):
        mode = path.lstat().st_mode
        if stat.S_ISDIR(mode):
            continue
        if not stat.S_ISREG(mode) or path != path.resolve():
            raise ValueError("Only physical regular staged notice files may be exported")
        sources.append(path)
    if not sources:
        raise ValueError("No staged notices to export")

    records = []
    for source in sources:
        original = source.read_bytes()
        sha = digest(original)
        relative_object = f"objects/sha256/{sha}.gz"
        obj = store / relative_object
        packed = gzip.compress(original, compresslevel=9, mtime=0)
        # A prior writer may use a different lossless gzip encoding. Accept
        # its one existing object only after exact byte identity verification.
        if not obj.exists():
            try:
                atomic_record(obj, packed)
            except ValueError:
                if obj.is_symlink() or not obj.is_file():
                    raise
        if obj.is_symlink() or not obj.is_file():
            raise ValueError("Invalid local notice object")
        stored = obj.read_bytes()
        if gzip.decompress(stored) != original:
            raise ValueError("Local notice object does not preserve original bytes")
        records.append({"path": source.relative_to(stage).as_posix(),
                        "original_sha256": sha, "original_bytes": len(original),
                        "object": relative_object, "stored_sha256": digest(stored),
                        "stored_bytes": len(stored), "compression": "gzip"})
    manifest = {"format": "my-local-notices.v1", "package": package, "files": records}
    encoded = (json.dumps(manifest, indent=2, sort_keys=True) + "\n").encode()
    relative_record = f"packages/{package}/{digest(encoded)}.json"
    record_path = store / relative_record
    atomic_record(record_path, encoded)
    # Re-read every object and the exact immutable record, including every
    # original staged path, before removing anything from this private stage.
    if record_path.read_bytes() != encoded:
        raise ValueError("Local notice manifest changed")
    for source, row in zip(sources, records):
        original = source.read_bytes()
        stored = (store / row["object"]).read_bytes()
        if (digest(original) != row["original_sha256"] or len(original) != row["original_bytes"]
                or digest(stored) != row["stored_sha256"] or len(stored) != row["stored_bytes"]
                or gzip.decompress(stored) != original):
            raise ValueError("Local notice verification failed")
    for source in sources:
        source.unlink()
    for directory in sorted((p for p in notices.rglob("*") if p.is_dir()), key=lambda p: len(p.parts), reverse=True):
        try:
            directory.rmdir()
        except OSError:
            pass
    try:
        notices.rmdir()
    except OSError:
        pass
    return relative_record


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--stage-root", type=Path, required=True)
    parser.add_argument("--notice-root", type=Path, required=True)
    parser.add_argument("--external", type=Path, required=True)
    parser.add_argument("--package", required=True)
    parser.add_argument("--exclude-root", type=Path, action="append", default=[])
    args = parser.parse_args()
    print(local_notice_export(args.stage_root, args.notice_root, args.external, args.package,
                              disposable_roots=tuple(args.exclude_root)))

if __name__ == "__main__":
    main()
