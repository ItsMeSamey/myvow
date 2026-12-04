#!/usr/bin/env python3
"""Create the verified Reverb worktree used by the Android build."""
import hashlib
import os
from pathlib import Path
import re
import subprocess
import tempfile


ROOT = Path(__file__).resolve().parents[2]
DONOR = ROOT / ".dependencies/kotlin-ui"
EFFECTIVE = DONOR.with_name("kotlin-ui-effective")
SETTINGS = ROOT / "android/settings.gradle.kts"
PATCH = ROOT / "android/reverb/opaque-dropdown-back.patch"
UPSTREAM = "https://github.com/SmallThingz/kotlin-ui.git"
IDENTITY = "VOW project"
EMAIL = "vow-build@invalid"
SUBJECT = "Apply VOW's opaque dropdown Back patch"


def declared_hash(settings, property_name, length):
    match = re.search(rf'^val {property_name} = "([0-9a-f]{{{length}}})"$', settings, re.MULTILINE)
    if match is None:
        raise SystemExit(f"Missing {property_name} in {SETTINGS}")
    return match.group(1)


def git(directory, *arguments, env, check=True):
    return subprocess.run(
        ["git", "--no-replace-objects", "-C", str(directory), *arguments],
        env=env, stdout=subprocess.PIPE, text=True, check=check,
    )


def output(directory, *arguments, env):
    return git(directory, *arguments, env=env).stdout.strip()


def effective_tree(directory, env):
    return output(directory, "show", "-s", "--format=%P%n%T", "HEAD", env=env).splitlines()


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
        raise SystemExit(f"Keep or commit your changes in {EFFECTIVE} before preparing Reverb")


def make_commit(revision, expected_tree, env):
    if git(DONOR, "cat-file", "-t", revision, env=env, check=False).stdout.strip() != "commit":
        git(DONOR, "fetch", "--no-tags", UPSTREAM, revision, env=env)
    with tempfile.TemporaryDirectory(prefix="vow-reverb-") as scratch:
        isolated_index = dict(env, GIT_INDEX_FILE=str(Path(scratch) / "index"))
        git(DONOR, "read-tree", revision, env=isolated_index)
        git(DONOR, "apply", "--cached", "--binary", "--whitespace=error", str(PATCH), env=isolated_index)
        tree = output(DONOR, "write-tree", env=isolated_index)
    if tree != expected_tree:
        raise SystemExit(f"Expected Reverb tree {expected_tree}, got {tree}")
    timestamp = output(DONOR, "show", "-s", "--format=%ct", revision, env=env)
    date = f"@{timestamp} +0000"
    identity = dict(
        env, GIT_AUTHOR_NAME=IDENTITY, GIT_AUTHOR_EMAIL=EMAIL,
        GIT_COMMITTER_NAME=IDENTITY, GIT_COMMITTER_EMAIL=EMAIL,
        GIT_AUTHOR_DATE=date, GIT_COMMITTER_DATE=date,
    )
    return output(
        DONOR, "-c", "commit.gpgSign=false", "-c", "i18n.commitEncoding=UTF-8",
        "commit-tree", tree, "-p", revision, "-m", SUBJECT, env=identity,
    )


def main():
    settings = SETTINGS.read_text()
    revision = declared_hash(settings, "nativeUiRevision", 40)
    expected_tree = declared_hash(settings, "nativeUiEffectiveTree", 40)
    patch_digest = declared_hash(settings, "nativeUiPatchSha256", 64)
    if hashlib.sha256(PATCH.read_bytes()).hexdigest() != patch_digest:
        raise SystemExit(f"Reverb patch does not match {SETTINGS}")
    env = {
        name: value for name, value in os.environ.items()
        if name not in ("GIT_DIR", "GIT_WORK_TREE", "GIT_INDEX_FILE")
    }
    validate_donor(env)
    clean_checkout(env)
    existing = EFFECTIVE.exists()
    if existing:
        if effective_tree(EFFECTIVE, env) == [revision, expected_tree]:
            return
        branch = git(EFFECTIVE, "symbolic-ref", "--quiet", "HEAD", env=env, check=False)
        marker = output(EFFECTIVE, "show", "-s", "--format=%an%n%ae%n%s", "HEAD", env=env).splitlines()
        if branch.returncode != 1 or marker != [IDENTITY, EMAIL, SUBJECT]:
            raise SystemExit(f"{EFFECTIVE} is not a detached VOW Reverb checkout")
    generated = make_commit(revision, expected_tree, env)
    if existing:
        git(EFFECTIVE, "checkout", "--detach", generated, env=env)
    else:
        git(DONOR, "worktree", "add", "--detach", str(EFFECTIVE), generated, env=env)
    clean_checkout(env)
    if effective_tree(EFFECTIVE, env) != [revision, expected_tree]:
        raise SystemExit(f"Effective Reverb checkout does not match {SETTINGS}")


if __name__ == "__main__":
    main()
