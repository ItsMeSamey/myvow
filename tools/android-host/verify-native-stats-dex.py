"""Check NativeStats in an optimized Android APK with SDK Build Tools dexdump."""

import argparse
from pathlib import Path
import re
import shutil
import subprocess
import tempfile
import zipfile


STATS_CLASS = "Lapp/smallthings/airbridge/NativeStats;"
BRIDGE_CLASS = "Lapp/smallthings/airbridge/NativeBridge;"
CLASS_HEADER = re.compile(r"^  Class descriptor\s*:\s*'([^']+)'$", re.MULTILINE)
MEMBER_SECTION = re.compile(
    r"^  (Static fields|Instance fields|Direct methods|Virtual methods)[ \t]*-$", re.MULTILINE
)
MEMBER_HEADER = re.compile(r"^    #\d+[ \t]+:", re.MULTILINE)
MEMBER_INFO = re.compile(
    r"^[ \t]+name[ \t]*:[ \t]*'([^']+)'\n"
    r"[ \t]+type[ \t]*:[ \t]*'([^']+)'\n"
    r"[ \t]+access[ \t]*:[ \t]*0x[0-9a-f]+[ \t]+\(([^)]*)\)",
    re.MULTILINE | re.IGNORECASE,
)
EXECUTABLE_CODE = re.compile(r"^[ \t]+insns size[ \t]*:[ \t]*[1-9]\d* 16-bit code units$", re.MULTILINE)
APK_DEX = re.compile(r"classes(?:[0-9]+)?\.dex")


def current_constructor(source):
    matches = re.findall(
        r'\.new_object\(\s*"app/smallthings/airbridge/NativeStats",\s*"([^"]+)"',
        source.read_text(),
    )
    if len(matches) != 1:
        raise ValueError(f"Expected one NativeStats JNI construction in {source}")
    return matches[0]


def class_definitions(dump):
    descriptors = list(CLASS_HEADER.finditer(dump))
    if not descriptors:
        raise ValueError("dexdump returned no class definitions")
    for index, definition in enumerate(descriptors):
        descriptor = definition[1]
        if descriptor in (STATS_CLASS, BRIDGE_CLASS):
            end = descriptors[index + 1].start() if index + 1 < len(descriptors) else len(dump)
            yield descriptor, dump[definition.end():end]


def class_members(body):
    sections = MEMBER_SECTION.split(body)
    members = {}
    for kind, text in zip(sections[1::2], sections[2::2]):
        for block in MEMBER_HEADER.split(text)[1:]:
            member = MEMBER_INFO.search(block)
            if member is None:
                raise ValueError(f"Malformed dexdump member in {kind}")
            name, descriptor, flags = member.groups()
            key = kind, name, descriptor
            if key in members:
                raise ValueError(f"Duplicate member: {key}")
            members[key] = set(flags.split()), bool(EXECUTABLE_CODE.search(block))
    return members


def read_jni_classes(apk_path, dexdump):
    classes = {}
    with zipfile.ZipFile(apk_path) as apk, tempfile.TemporaryDirectory(prefix="vow-dex-") as scratch:
        for entry in apk.infolist():
            if not APK_DEX.fullmatch(entry.filename):
                continue
            dex = Path(scratch) / "classes.dex"
            with apk.open(entry) as source, dex.open("wb") as output:
                shutil.copyfileobj(source, output)
            dump = subprocess.check_output([dexdump, dex], text=True, encoding="utf-8", errors="replace")
            for descriptor, body in class_definitions(dump):
                if descriptor in classes:
                    raise ValueError(f"Duplicate class definition: {descriptor}")
                classes[descriptor] = class_members(body)
            dex.unlink()
    missing = {STATS_CLASS, BRIDGE_CLASS} - classes.keys()
    if missing:
        raise ValueError("Missing class definitions: " + ", ".join(sorted(missing)))
    return classes


def require_member(members, key, *, required_flags=(), forbidden_flags=(), executable):
    flags, code = members.get(key, (set(), False))
    if key not in members or code != executable or not set(required_flags) <= flags or set(forbidden_flags) & flags:
        raise ValueError(f"Invalid or missing optimized DEX member: {key}")


def verify(apk, dexdump, jni_source):
    constructor = current_constructor(jni_source)
    classes = read_jni_classes(apk, dexdump)
    stats = classes[STATS_CLASS]
    require_member(stats, ("Direct methods", "<init>", constructor),
                   required_flags=("CONSTRUCTOR",), forbidden_flags=("STATIC", "NATIVE"), executable=True)
    require_member(stats, ("Instance fields", "receiveOnly", "Z"), forbidden_flags=("STATIC",), executable=False)
    require_member(stats, ("Virtual methods", "getReceiveOnly", "()Z"),
                   forbidden_flags=("STATIC", "NATIVE"), executable=True)
    require_member(classes[BRIDGE_CLASS], ("Direct methods", "stats", f"(J){STATS_CLASS}"),
                   required_flags=("STATIC", "NATIVE"), executable=False)
    print(f"Optimized DEX retains NativeStats{constructor}, its receive-only state, and NativeBridge.stats")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("apk", type=Path)
    parser.add_argument("--dexdump", type=Path, required=True)
    parser.add_argument(
        "--jni-source", type=Path,
        default=Path(__file__).resolve().parents[2] / "crates/airbridge-android/src/lib.rs",
    )
    args = parser.parse_args()
    try:
        verify(args.apk, args.dexdump, args.jni_source)
    except (OSError, ValueError, zipfile.BadZipFile, subprocess.CalledProcessError) as error:
        parser.exit(1, f"{error}\n")


if __name__ == "__main__":
    main()
