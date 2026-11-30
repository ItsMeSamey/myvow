"""Run with dbus-run-session -- /usr/bin/python3 tools/test_vow_mpris_surface.py."""
import json
import os
from pathlib import Path
import socket
import subprocess
import time
import unittest

from gi.repository import Gio, GLib

ROOT = "org.mpris.MediaPlayer2"
PLAYER = ROOT + ".Player"
PATH = "/org/mpris/MediaPlayer2"
BINARY = os.environ.get("VOW_DESKTOP_BINARY", Path(__file__).resolve().parents[1] / "target/debug/airbridge-desktop")


class Surface(unittest.TestCase):
    def setUp(self):
        self.bus = Gio.bus_get_sync(Gio.BusType.SESSION, None)
        self.channel, endpoint = socket.socketpair(type=socket.SOCK_SEQPACKET)
        self.child = subprocess.Popen([BINARY, "--desktop-media-session"], stdin=endpoint)
        endpoint.close()
        self.channel.settimeout(2)
        self.prefix = ROOT + f".VOWRemote.p{self.child.pid}.id"

    def tearDown(self):
        self.channel.close()
        try:
            self.child.wait(2)
        finally:
            self.child.kill()
            self.child.wait()

    def call(self, name, iface, method, args=None):
        return self.bus.call_sync(name, PATH, iface, method, args, None,
                                  Gio.DBusCallFlags.NONE, 2000, None)

    def wait_names(self, expected):
        for _ in range(100):
            names = self.bus.call_sync("org.freedesktop.DBus", "/org/freedesktop/DBus",
                                       "org.freedesktop.DBus", "ListNames", None, None,
                                       Gio.DBusCallFlags.NONE, 2000, None).unpack()[0]
            if {n for n in names if n.startswith(self.prefix)} == expected:
                return
            time.sleep(.02)
        self.fail(f"expected {expected}, got {names}")

    def test_two_players(self):
        a = dict(id=1, name="Radio", playback="Paused", track="/track/abc", title="Song",
                 artist="Singer", art="file:///tmp/test-cover.jpg", duration_ms=20000,
                 position_ms=3000, can_play=True, can_pause=True, absolute_seek=True,
                 can_next=False, can_previous=False)
        b = dict(a, id=2, name="Other", can_play=False)
        self.channel.send(json.dumps([a, b]).encode())
        n, m = self.prefix + "1", self.prefix + "2"
        self.wait_names({n, m})
        self.call(n, "org.freedesktop.DBus.Peer", "Ping")
        props = self.call(n, "org.freedesktop.DBus.Properties", "GetAll",
                          GLib.Variant("(s)", (PLAYER,))).unpack()[0]
        self.assertEqual(props["Metadata"]["xesam:artist"], ["Singer"])
        self.assertEqual(props["Metadata"]["mpris:artUrl"], a["art"])
        self.assertEqual(props["Position"], 3000000)
        self.call(n, PLAYER, "Play")
        self.assertEqual(json.loads(self.channel.recv(512))["id"], 1)
        self.call(n, PLAYER, "PlayPause")
        self.assertEqual(json.loads(self.channel.recv(512))["action"], "Play")
        with self.assertRaises(GLib.Error):
            self.call(m, PLAYER, "Play")
        self.call(n, PLAYER, "SetPosition", GLib.Variant("(ox)", ("/track/stale", 1000000)))
        self.call(n, PLAYER, "SetPosition", GLib.Variant("(ox)", ("/track/abc", -1000000)))
        self.call(n, PLAYER, "SetPosition", GLib.Variant("(ox)", ("/track/abc", 21000000)))
        self.call(n, PLAYER, "Seek", GLib.Variant("(x)", (2000000,)))
        command = json.loads(self.channel.recv(512))
        self.assertEqual((command["action"], command["position_ms"]), ("SeekTo", 5000))
        changes = {}
        def changed(bus, sender, path, interface, signal, parameters):
            changes[signal] = parameters.unpack()

        match = self.bus.signal_subscribe(None, None, None, PATH, None, Gio.DBusSignalFlags.NONE, changed)
        self.addCleanup(self.bus.signal_unsubscribe, match)
        self.wait_names({n, m})  # round trip after installing the match
        self.channel.send(json.dumps([dict(b, title="Updated", art=None, position_ms=8000)]).encode())
        self.wait_names({m})
        props = self.call(m, "org.freedesktop.DBus.Properties", "GetAll",
                          GLib.Variant("(s)", (PLAYER,))).unpack()[0]
        self.assertEqual(props["Metadata"]["xesam:title"], "Updated")
        self.assertNotIn("mpris:artUrl", props["Metadata"])
        for _ in range(100):
            while GLib.MainContext.default().iteration(False):
                pass
            if {"PropertiesChanged", "Seeked"}.issubset(changes):
                break
            time.sleep(.01)
        self.assertEqual(changes["Seeked"], (8000000,))
        self.assertEqual(changes["PropertiesChanged"][1]["Metadata"]["xesam:title"], "Updated")
        self.channel.shutdown(socket.SHUT_RDWR)
        self.wait_names(set())


if __name__ == "__main__":
    unittest.main()
