#!/usr/bin/env python3
"""Prepare the pinned kotlin-ui worktree used by the Android build."""
import os
from pathlib import Path
import re
import subprocess


ROOT = Path(__file__).resolve().parents[2]
DONOR = ROOT / ".dependencies/kotlin-ui"
EFFECTIVE = DONOR.with_name("kotlin-ui-effective")
SETTINGS = ROOT / "android/settings.gradle.kts"
UPSTREAM = "https://github.com/SmallThingz/kotlin-ui.git"


def pinned_revision():
    match = re.search(r'^val nativeUiRevision = "([0-9a-f]{40})"$', SETTINGS.read_text(), re.MULTILINE)
    if match is None:
        raise SystemExit(f"Missing nativeUiRevision in {SETTINGS}")
    return match.group(1)


def git(directory, *arguments, env, check=True):
    return subprocess.run(
        ["git", "--no-replace-objects", "-C", str(directory), *arguments],
        env=env, stdout=subprocess.PIPE, text=True, check=check,
    )


def output(directory, *arguments, env):
    return git(directory, *arguments, env=env).stdout.strip()


def validate_donor(env):
    if not DONOR.exists():
        DONOR.parent.mkdir(parents=True, exist_ok=True)
        subprocess.run(["git", "clone", "--bare", UPSTREAM, str(DONOR)], check=True, env=env)
    bare = output(DONOR, "rev-parse", "--is-bare-repository", env=env) == "true"
    option = "--absolute-git-dir" if bare else "--show-toplevel"
    if Path(output(DONOR, "rev-parse", option, env=env)).resolve() != DONOR.resolve():
        raise SystemExit(f"{DONOR} must be its own Git repository")


def clean_checkout(env):
    if not EFFECTIVE.exists():
        return
    checkout = output(EFFECTIVE, "rev-parse", "--show-toplevel", env=env)
    if Path(checkout).resolve() != EFFECTIVE.resolve():
        raise SystemExit(f"{EFFECTIVE} must be its own Git worktree")
    common = ("rev-parse", "--path-format=absolute", "--git-common-dir")
    if output(EFFECTIVE, *common, env=env) != output(DONOR, *common, env=env):
        raise SystemExit(f"{EFFECTIVE} belongs to a different Git repository")
    if output(EFFECTIVE, "status", "--porcelain=v1", "--untracked-files=all", env=env):
        raise SystemExit(f"Keep or commit your changes in {EFFECTIVE} before preparing kotlin-ui")


def main():
    revision = pinned_revision()
    env = {key: value for key, value in os.environ.items()
           if key not in ("GIT_DIR", "GIT_WORK_TREE", "GIT_INDEX_FILE")}
    validate_donor(env)
    clean_checkout(env)
    if git(DONOR, "cat-file", "-t", revision, env=env, check=False).stdout.strip() != "commit":
        git(DONOR, "fetch", "--no-tags", UPSTREAM, revision, env=env)
    if EFFECTIVE.exists():
        if output(EFFECTIVE, "rev-parse", "HEAD", env=env) == revision:
            return
        if git(EFFECTIVE, "symbolic-ref", "--quiet", "HEAD", env=env, check=False).returncode != 1:
            raise SystemExit(f"Refusing to replace a branch in {EFFECTIVE}")
        git(EFFECTIVE, "checkout", "--detach", revision, env=env)
    else:
        git(DONOR, "worktree", "add", "--detach", str(EFFECTIVE), revision, env=env)
    clean_checkout(env)


if __name__ == "__main__":
    main()
