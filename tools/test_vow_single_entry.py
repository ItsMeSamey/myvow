"""Private native executable tests; no current daemon, audio or user data."""
import os
from pathlib import Path
import struct
import subprocess
import unittest
import zlib

ROOT = Path(__file__).resolve().parents[1]
BINARY = Path(os.environ.get("VOW_DESKTOP_BINARY", ROOT / "target/debug/myvow")).resolve()


def png_fixture():
    def chunk(name, data):
        return struct.pack(">I", len(data)) + name + data + struct.pack(">I", zlib.crc32(name + data))
    return (b"\x89PNG\r\n\x1a\n" + chunk(b"IHDR", struct.pack(">IIBBBBB", 2, 2, 8, 2, 0, 0, 0))
            + chunk(b"IDAT", zlib.compress(b"\0\xff\0\0\0\xff\0" * 2)) + chunk(b"IEND", b""))


class SingleEntry(unittest.TestCase):
    def call(self, *args, data=b""):
        env = dict(os.environ, DISPLAY="invalid:0", WAYLAND_DISPLAY="invalid-wayland", QT_QPA_PLATFORM="invalid-platform")
        return subprocess.run([str(BINARY), *args], input=data, capture_output=True, env=env, timeout=15)

    def test_native_entry_has_no_qt_needed(self):
        result = subprocess.run(["readelf", "-d", str(BINARY)], capture_output=True, check=True)
        self.assertNotIn(b"libQt", result.stdout)

    def test_headless_help_and_smoke_without_display(self):
        for args in [("--help",), ("--smoke",)]:
            with self.subTest(args=args):
                result = self.call(*args)
                self.assertEqual(result.returncode, 0, result.stderr)
                self.assertNotIn(b"Qt", result.stderr)

    def test_native_artwork_decoder_under_existing_limit(self):
        result = self.call("--normalize-local-artwork", data=png_fixture())
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertTrue(result.stdout.startswith(b"\xff\xd8") and result.stdout.endswith(b"\xff\xd9"))
        malformed = self.call("--normalize-local-artwork", data=b"bad synthetic image")
        self.assertEqual(malformed.returncode, 0, malformed.stderr)
        self.assertEqual(malformed.stdout, b"")

    def test_bad_headless_arguments_do_not_load_gui(self):
        result = self.call("--daemon", "unexpected")
        self.assertNotEqual(result.returncode, 0)
        self.assertIn(b"MyVow --daemon:", result.stderr)
        self.assertIn(b"no additional arguments", result.stderr)
        self.assertNotIn(b"Qt", result.stderr)


if __name__ == "__main__":
    unittest.main()
