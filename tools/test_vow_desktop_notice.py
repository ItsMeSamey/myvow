"""Exercise VOW_DESKTOP_BINARY on a private dbus-daemon. The mock uses PyQt5.QtDBus."""
import json
import os
from pathlib import Path
import socket
import struct
import subprocess
import tempfile
import time
import unittest
import zlib

from PyQt5.QtCore import QCoreApplication, QObject, QVariant, pyqtSlot
from PyQt5.QtDBus import QDBus, QDBusConnection, QDBusMessage

ROOT = Path(__file__).resolve().parents[1]
BINARY = Path(os.environ.get("VOW_DESKTOP_BINARY", ROOT / "target/debug/airbridge-desktop")).resolve()
NAME = "org.freedesktop.Notifications"
PATH = "/org/freedesktop/Notifications"


def uint(value):
    variant = QVariant(value)
    variant.convert(QVariant.UInt)
    return variant


class NotificationService(QObject):
    def __init__(self, bus):
        super().__init__()
        self.bus = bus
        self.requests = []
        self.closes = []
        self.last_id = 40
        self.capabilities_calls = 0
        self.next_reply = None
        self.held_reply = None

    @pyqtSlot(result="QStringList")
    def GetCapabilities(self):
        self.capabilities_calls += 1
        return ["body", "body-markup"]

    @pyqtSlot(str, "uint", str, str, str, "QStringList", "QVariantMap", int, QDBusMessage, result="uint")
    def Notify(self, app, replaces, icon, title, body, actions, hints, timeout, message):
        self.requests.append((app, replaces, icon, title, body, actions, hints, timeout))
        response, self.next_reply = self.next_reply, None
        if response == "error":
            message.setDelayedReply(True)
            self.bus.send(message.createErrorReply("org.freedesktop.DBus.Error.Failed", "Temporary failure"))
            return 0
        if not replaces:
            self.last_id += 1
        notice_id = replaces or self.last_id
        if response in ("dismiss", "hold"):
            message.setDelayedReply(True)
            self.held_reply = message.createReply([uint(notice_id)])
            if response == "dismiss":
                self.dismiss(notice_id)
        return notice_id

    def dismiss(self, notice_id):
        signal = QDBusMessage.createSignal(PATH, NAME, "NotificationClosed")
        signal.setArguments([uint(notice_id), uint(2)])
        self.bus.send(signal)

    @pyqtSlot("uint")
    def CloseNotification(self, notice_id):
        self.closes.append(notice_id)


def write_cover(path):
    def chunk(kind, data):
        return (struct.pack(">I", len(data)) + kind + data
                + struct.pack(">I", zlib.crc32(kind + data)))

    path.write_bytes(b"\x89PNG\r\n\x1a\n" + chunk(b"IHDR", struct.pack(">IIBBBBB", 1, 1, 8, 2, 0, 0, 0))
                     + chunk(b"IDAT", zlib.compress(b"\x00\x34\x56\x78")) + chunk(b"IEND", b""))
    return path.as_uri()


class DesktopNotice(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.app = QCoreApplication.instance() or QCoreApplication([])

    def setUp(self):
        self.assertTrue(BINARY.is_file(), f"Set VOW_DESKTOP_BINARY to the built airbridge-desktop ELF: {BINARY}")
        folder = tempfile.TemporaryDirectory()
        self.addCleanup(folder.cleanup)
        bus_socket = Path(folder.name) / "bus"
        address = f"unix:path={bus_socket}"
        daemon = subprocess.Popen(["dbus-daemon", "--session", "--nofork", f"--address={address}"])
        self.addCleanup(self.stop_process, daemon)
        deadline = time.monotonic() + 2
        while not bus_socket.exists():
            if daemon.poll() is not None or time.monotonic() >= deadline:
                self.fail("Private dbus-daemon failed to start")
            time.sleep(.005)
        bus_name = f"notice-fixture-{daemon.pid}"
        self.bus = QDBusConnection.connectToBus(address, bus_name)
        self.addCleanup(QDBusConnection.disconnectFromBus, bus_name)
        self.service = NotificationService(self.bus)
        self.assertTrue(self.bus.registerObject(PATH, NAME, self.service, QDBusConnection.ExportAllSlots))
        self.assertTrue(self.bus.registerService(NAME), self.bus.lastError().message())
        self.requests = self.service.requests
        self.closes = self.service.closes
        self.channel, endpoint = socket.socketpair(type=socket.SOCK_SEQPACKET)
        with endpoint:
            self.child = subprocess.Popen([BINARY, "--desktop-media-session"], stdin=endpoint,
                                          env=dict(os.environ, DBUS_SESSION_BUS_ADDRESS=address))
        self.addCleanup(self.stop_process, self.child)
        self.addCleanup(self.channel.close)
        self.player = dict(id=1, name="Radio", playback="Playing", track="/track/abc",
                           title="Track", artist="Artist", art=None, duration_ms=120000,
                           position_ms=1000, can_play=False, can_pause=True, absolute_seek=False,
                           can_next=False, can_previous=False, audio_peer="Phone")

    @staticmethod
    def stop_process(process):
        if process.poll() is None:
            process.terminate()
        try:
            process.wait(2)
        except subprocess.TimeoutExpired:
            process.kill()
            process.wait(2)

    def send(self, *players):
        self.channel.send(json.dumps(players).encode())

    def wait(self, condition):
        until = time.monotonic() + 3
        while time.monotonic() < until:
            self.app.processEvents()
            if condition():
                return
            time.sleep(.005)
        self.fail(f"Timed out. Notify={self.requests}, CloseNotification={self.closes}, "
                  f"helper status={self.child.poll()}")

    def wait_position(self, target):
        name = f"org.mpris.MediaPlayer2.VOWRemote.p{self.child.pid}.id1"

        def reached():
            query = QDBusMessage.createMethodCall(name, "/org/mpris/MediaPlayer2",
                                                  "org.freedesktop.DBus.Properties", "Get")
            query.setAutoStartService(False)
            query.setArguments(["org.mpris.MediaPlayer2.Player", "Position"])
            reply = self.bus.call(query, QDBus.Block, 200)
            if reply.type() != QDBusMessage.ReplyMessage:
                return False
            return reply.arguments()[0] >= target * 1000
        self.wait(reached)

    def test_source_replacement_and_close(self):
        p = self.player
        self.send(dict(p, audio_peer=None))
        self.wait_position(1000)
        self.assertFalse(self.requests)
        self.send(p)
        self.wait(lambda: len(self.requests) == 1)
        app, replaces, icon, title, body, actions, hints, timeout = self.requests[0]
        self.assertEqual((app, replaces, title, body), ("VOW", 0, "Track", "Artist · Radio · Phone"))
        self.assertEqual((hints["urgency"], hints["suppress-sound"], timeout), (b"\x00", True, -1))
        self.assertNotIn("image-path", hints)
        self.send(dict(p, position_ms=21000))
        self.wait_position(21000)
        with tempfile.TemporaryDirectory() as temp:
            art = write_cover(Path(temp) / "cover fixture.png")
            with_art = dict(p, artist="A&B <Artist>", art=art)
            self.send(with_art)
            self.wait(lambda: len(self.requests) >= 2)
            self.assertEqual(self.requests[1][1], 41)
            self.assertEqual(self.requests[1][4], "A&amp;B &lt;Artist&gt; · Radio · Phone")
            self.assertEqual(self.requests[1][6]["image-path"], art)
            self.send(dict(with_art, art=None))
            self.wait(lambda: len(self.requests) >= 3)
            self.assertNotIn("image-path", self.requests[2][6])
            self.send(with_art, dict(p, id=2, title="Another track", track="/track/def"))
            self.wait(lambda: len(self.requests) >= 4)
            self.assertEqual(self.requests[3][3:5], ("Audio from Phone", ""))
            self.assertNotIn("image-path", self.requests[3][6])
            self.assertEqual([r[1] for r in self.requests], [0, 41, 41, 41])

        self.send(dict(p, audio_peer=None))
        self.wait(lambda: self.closes == [41])
        self.send(p)
        self.wait(lambda: len(self.requests) == 5)
        self.assertEqual(self.requests[-1][1], 0)
        self.channel.close()
        self.wait(lambda: self.child.poll() is not None)
        self.assertEqual((self.child.returncode, self.closes), (0, [41, 42]))

    def test_late_initial_reply_closes_its_original_id(self):
        self.service.next_reply = "hold"
        self.send(self.player)
        self.wait(lambda: self.service.held_reply is not None)
        # Exceed the normal 750 ms call timeout and its initial retry delay.
        deadline = time.monotonic() + 1.2
        self.wait(lambda: time.monotonic() >= deadline)
        self.send(dict(self.player, position_ms=25000))
        self.wait_position(25000)
        self.send(dict(self.player, audio_peer=None, position_ms=50000))
        self.wait_position(50000)
        self.assertEqual([request[1] for request in self.requests], [0])
        self.assertTrue(self.bus.send(self.service.held_reply))
        self.wait(lambda: self.closes == [41])
        self.assertEqual(len(self.requests), 1)

    def test_transient_create_failure_retries_unchanged_source(self):
        self.service.next_reply = "error"
        self.send(self.player)
        self.wait(lambda: len(self.requests) >= 2)
        self.assertEqual(self.requests[0], self.requests[1])
        self.assertEqual([request[1] for request in self.requests], [0, 0])
        self.send()
        self.wait(lambda: self.closes == [41])

    def test_transient_replace_failure_keeps_id(self):
        self.send(self.player)
        self.wait(lambda: len(self.requests) == 1)
        self.service.next_reply = "error"
        self.send(dict(self.player, artist="Updated artist"))
        self.wait(lambda: len(self.requests) >= 3)
        self.assertEqual(self.requests[1], self.requests[2])
        self.assertEqual([request[1] for request in self.requests], [0, 41, 41])
        self.send()
        self.wait(lambda: self.closes == [41])

    def test_ending_source_cancels_transient_retry(self):
        self.service.next_reply = "error"
        self.send(self.player)
        self.wait(lambda: len(self.requests) == 1)
        self.send(dict(self.player, audio_peer=None, position_ms=25000))
        self.wait_position(25000)
        capabilities_calls = self.service.capabilities_calls
        # Observe the idle service across the first scheduled retry.
        deadline = time.monotonic() + 1.2
        self.wait(lambda: time.monotonic() >= deadline)
        self.assertEqual(len(self.requests), 1)
        self.assertEqual(self.closes, [])
        self.assertEqual(self.service.capabilities_calls, capabilities_calls)

    def test_pause_and_generic_audio(self):
        p = self.player
        self.send(p)
        self.wait(lambda: len(self.requests) == 1)
        paused = dict(p, playback="Paused")
        self.send(paused)
        self.wait(lambda: self.closes == [41])
        generic = dict(p, id=0, track="/org/mpris/MediaPlayer2/track/audio",
                       title="Audio from Phone", name="Phone", artist=None)
        self.send(paused, generic)
        self.wait(lambda: len(self.requests) == 2)
        self.assertEqual(self.requests[1][1:5], (0, "audio-headphones", "Audio from Phone", ""))
        self.child.terminate()
        self.wait(lambda: self.child.poll() is not None)
        self.assertEqual((self.child.returncode, self.closes), (0, [41, 42]))

    def test_dismiss_before_first_notify_reply(self):
        self.exercise_early_dismissal(replace=False)

    def test_dismiss_during_replacement(self):
        self.exercise_early_dismissal(replace=True)

    def exercise_early_dismissal(self, replace):
        p = self.player
        expected = [(0, "Track")]
        if replace:
            self.send(p)
            self.wait(lambda: len(self.requests) == 1)
            p = dict(p, artist="Updated artist")
            expected.append((41, "Track"))
        self.service.next_reply = "dismiss"
        self.send(p)
        self.wait(lambda: self.service.held_reply is not None)
        with tempfile.TemporaryDirectory() as temp:
            art = write_cover(Path(temp) / "late.png")
            self.send(dict(p, art=art, position_ms=25000))
            self.wait_position(25000)
            self.assertTrue(self.bus.send(self.service.held_reply))
            self.wait_position(25000)
        self.send(dict(p, title="Next", track="/track/next"))
        self.wait(lambda: any(r[3] == "Next" for r in self.requests))
        self.assertEqual([(r[1], r[3]) for r in self.requests], expected + [(0, "Next")])
        self.send()
        self.wait(lambda: self.closes == [42])

    def test_dismissed_track_stays_quiet(self):
        p = self.player
        self.send(p)
        self.wait(lambda: len(self.requests) == 1)
        # A round trip through the helper's main loop lets it finish handling
        # the Notify reply before a person dismisses the displayed entry. Repeat
        # after the signal, before the independent socket supplies new artwork.
        self.wait_position(1000)
        self.service.dismiss(41)
        self.wait_position(1000)
        with tempfile.TemporaryDirectory() as temp:
            art = write_cover(Path(temp) / "updated.png")
            self.send(dict(p, art=art, position_ms=25000))
            self.wait_position(25000)
        self.send(dict(p, title="Next", track="/track/next"))
        self.wait(lambda: any(r[3] == "Next" for r in self.requests))
        self.assertEqual([(r[1], r[3]) for r in self.requests], [(0, "Track"), (0, "Next")])
        self.send()
        self.wait(lambda: self.closes == [42])


if __name__ == "__main__":
    unittest.main()
