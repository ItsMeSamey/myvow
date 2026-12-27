# SPDX-License-Identifier: Apache-2.0
"""Trusted small app bootstrap for the separately pinned SmallThingz UI stager."""
import argparse
import hashlib
import os
from pathlib import Path
import re
import stat
import tarfile


def require(ok, message):
    if not ok:
        raise ValueError(message)


def read_regular(path, limit, nofollow=False):
    flags = os.O_RDONLY | os.O_CLOEXEC | os.O_NONBLOCK
    if nofollow:
        flags |= os.O_NOFOLLOW
    with os.fdopen(os.open(path, flags), "rb") as stream:
        require(stat.S_ISREG(os.fstat(stream.fileno()).st_mode), "expected regular UI input")
        data = stream.read(limit + 1)
    require(len(data) <= limit, "UI input exceeds size limit")
    return data


def sha(data):
    return hashlib.sha256(data).hexdigest()


def run(lock, stage_lock, selection, cache, policy, namespace="", archive=None, helper=None):
    # No archive member ever becomes executable. Both sources are independently
    # pinned and checked before executing the exact raw helper bytes in memory.
    pin = re.fullmatch(rb"_ui_commit=([a-f0-9]{40})\n_ui_sha256=([a-f0-9]{64})\n",
                       read_regular(lock, 128, True))
    require(pin is not None, "expected exact ui.lock")
    commit, digest = (v.decode("ascii") for v in pin.groups())
    stage_pin = re.fullmatch(rb"_ui_helper_sha256=([a-f0-9]{64})\n"
                             rb"_ui_selection_sha256=([a-f0-9]{64})\n",
                             read_regular(stage_lock, 256, True))
    require(stage_pin is not None, "expected exact ui.stage.lock")
    helper_digest, selection_digest = (v.decode("ascii") for v in stage_pin.groups())
    archive = archive or lock.with_name(f"smallthingz-ui-{commit}.tar.gz")
    helper = helper or lock.with_name(f"smallthingz-stage-{helper_digest}.py")
    # makepkg may provide source symlinks to its verified source cache; their
    # content is authenticated by the independently pinned digests, not paths.
    data = read_regular(archive, 32 * 1024 * 1024)
    require(sha(data) == digest, "UI SHA-256 mismatch")
    source = read_regular(helper, 128 * 1024)
    require(sha(source) == helper_digest, "UI helper SHA-256 mismatch")
    manifest = read_regular(selection, 8192, True)
    require(sha(manifest) == selection_digest, "UI selection SHA-256 mismatch")
    module = {"__name__": "verified_smallthingz_stage_ui", "__file__": str(helper)}
    exec(compile(source, "<verified SmallThingz stage_ui.py>", "exec"), module)
    require(callable(module.get("stage_verified_selection")), "verified UI helper lacks selective staging API")
    return module["stage_verified_selection"](data, commit, digest, manifest,
        selection_digest, helper_digest, cache, policy, namespace)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__, allow_abbrev=False)
    parser.add_argument("--lock", type=Path, default=Path("ui.lock"))
    parser.add_argument("--stage-lock", type=Path, default=Path("ui.stage.lock"))
    parser.add_argument("--selection", type=Path, default=Path("ui.sources.sha256"))
    parser.add_argument("--archive", type=Path, default=os.getenv("SMALLTHINGZ_UI_ARCHIVE"))
    parser.add_argument("--helper", type=Path, default=os.getenv("SMALLTHINGZ_UI_HELPER"))
    parser.add_argument("--cache", type=Path, required=True)
    parser.add_argument("--policy", choices=("content-json-v1", "archive-manifest-v1"), required=True)
    parser.add_argument("--namespace", default="")
    args = parser.parse_args()
    try:
        print(run(args.lock, args.stage_lock, args.selection, args.cache,
                  args.policy, args.namespace, args.archive, args.helper))
    except (OSError, ValueError, EOFError, tarfile.TarError) as exc:
        parser.error(str(exc))
