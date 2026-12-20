"""Prepare, lock and publish verified offline copies; never edit a live DB."""

import argparse
import fcntl
import hashlib
import json
import os
import shutil
import stat
import time
from contextlib import contextmanager
from dataclasses import dataclass
from pathlib import Path

from .filesystem import file_hash, save_json, sync_tree


def require_offline_path(value):
    root = Path(value).resolve()
    if root == Path("/") or any(
        base == root or base in root.parents
        for base in (
            Path("/var/lib/bds").resolve(),
            Path("/opt/bedrock").resolve(),
            Path("/etc/bds").resolve(),
        )
    ):
        raise ValueError("Production and backup trees are forbidden")
    return root


def require_regular_tree(path):
    """Refuse links and cross-copy sharing before an editable database is opened."""
    if path.is_symlink() or not path.is_dir():
        raise ValueError("Workspace tree must be an existing, independent directory")
    for entry in path.rglob("*"):
        info = entry.lstat()
        if stat.S_ISDIR(info.st_mode):
            continue
        if not stat.S_ISREG(info.st_mode) or info.st_nlink != 1:
            raise ValueError(f"Non-regular or hardlinked workspace entry: {entry}")


@dataclass(frozen=True)
class Workspace:
    """Verified offline copies; open() holds the shared build/rehearsal lock."""

    root: Path

    @classmethod
    @contextmanager
    def open(cls, value):
        root = require_offline_path(value)
        if any(
            not (root / (label + "-verified.json")).is_file()
            for label in ("source", "baseline")
        ):
            raise ValueError("Verified independent-copy markers are required")
        descriptor = os.open(
            root / ".restore.lock", os.O_RDWR | os.O_CREAT | os.O_NOFOLLOW, 0o600
        )
        try:
            fcntl.flock(descriptor, fcntl.LOCK_EX | fcntl.LOCK_NB)
            yield cls(root)
        finally:
            os.close(descriptor)

    def copy(self, name):
        if name not in ("source-copy", "baseline-copy", "candidate-copy"):
            raise ValueError("Unknown workspace member")
        path = self.root / name
        if path.is_symlink() or path.resolve().parent != self.root:
            raise ValueError("Workspace member must not redirect elsewhere")
        return path

    def prepare_candidate(self):
        for name in ("source-copy", "baseline-copy"):
            require_regular_tree(self.copy(name))
        if self.copy("candidate-copy").exists():
            raise ValueError(
                "Candidate already exists; retain or remove it explicitly before rebuilding"
            )
        if (self.root / "restore-report.json").exists():
            raise ValueError(
                "Workspace already has a verification report; use a fresh workspace"
            )

    def publish_restore(self, result):
        sync_tree(self.copy("candidate-copy"))
        save_json(self.root / "restore-report.json", result)

    @contextmanager
    def rehearsal(self, manager_commit):
        started = time.monotonic()
        outcome = self.root / "rehearsal-report.json"
        result = {"status": "running", "manager_commit": manager_commit}
        save_json(outcome, result)
        try:
            yield result
        except BaseException as error:
            save_json(
                outcome,
                {
                    "status": "failed",
                    "manager_commit": manager_commit,
                    "error": type(error).__name__ + ": " + str(error),
                },
            )
            raise
        result["seconds"] = round(time.monotonic() - started, 2)
        save_json(outcome, result)


def seed(workspace, label, snapshot):
    if label not in ("source", "baseline"):
        raise ValueError("Label must be source or baseline")
    root = require_offline_path(workspace)
    source = Path(snapshot).resolve(strict=True)
    if (
        (source / "data").is_symlink()
        or (source / "snapshot.json").is_symlink()
    ):
        raise ValueError("Root/link paths cannot be used as snapshot workspace inputs")
    if root == source or source in root.parents or root in source.parents:
        raise ValueError("Snapshot and workspace must be disjoint")
    metadata_bytes = (source / "snapshot.json").read_bytes()
    metadata = json.loads(metadata_bytes)
    if (
        metadata.get("schema") != 1
        or not metadata.get("id")
        or not isinstance(metadata.get("files"), dict)
    ):
        raise ValueError("Completed schema-1 snapshot required")
    root.mkdir(mode=0o700, parents=True, exist_ok=True)
    root.chmod(0o700)
    target = root / (label + "-copy")
    if target.exists() or target.is_symlink():
        raise ValueError("Workspace copy already exists; do not overwrite evidence")
    started = time.monotonic()

    def copy_regular(src, dst):
        if not stat.S_ISREG(Path(src).lstat().st_mode):
            raise ValueError("Snapshot contains a link/special file")
        return shutil.copy2(src, dst)

    # Reject directory links too; copytree must never follow them into a live world.
    for entry in (source / "data").rglob("*"):
        mode = entry.lstat().st_mode
        if not stat.S_ISREG(mode) and not stat.S_ISDIR(mode):
            raise ValueError("Snapshot contains a link/special file")
    shutil.copytree(source / "data", target, copy_function=copy_regular)
    require_regular_tree(target)
    actual = {str(p.relative_to(target)) for p in target.rglob("*") if p.is_file()}
    if actual != set(metadata["files"]):
        raise ValueError("Snapshot file membership differs")
    for name, expected in metadata["files"].items():
        relative = Path(name)
        if relative.is_absolute() or ".." in relative.parts:
            raise ValueError("Unsafe manifest path")
        path = target / relative
        original = source / "data" / relative
        if path.stat().st_size != expected["bytes"]:
            raise ValueError("Snapshot size mismatch")
        digest = file_hash(path)
        if digest != expected["sha256"]:
            raise ValueError("Snapshot checksum mismatch")
        if (path.stat().st_dev, path.stat().st_ino) == (
            original.stat().st_dev,
            original.stat().st_ino,
        ):
            raise ValueError("Workspace shares a snapshot inode")
    (root / (label + "-snapshot.json")).write_bytes(metadata_bytes)
    proof = {
        "id": metadata["id"],
        "label": label,
        "verified_files": len(actual),
        "snapshot_sha256": hashlib.sha256(metadata_bytes).hexdigest(),
        "independent_inodes": True,
        "seconds": round(time.monotonic() - started, 2),
    }
    (root / (label + "-verified.json")).write_text(json.dumps(proof, indent=2))
    return proof


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("workspace")
    parser.add_argument("label", choices=("source", "baseline"))
    parser.add_argument("snapshot")
    args = parser.parse_args()
    print(json.dumps(seed(args.workspace, args.label, args.snapshot)))
