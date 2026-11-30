"""Measure receiver MPRIS Next to the callback of a generated source on two private session buses.

Start a paired sender and receiver on separate private buses with Receive enabled.
Pass their explicit bus addresses to this script. The only controlled player is
the generated source registered here. Both endpoints use this process's clock.
"""
import argparse
import json
import math
import os
import queue
import random
import statistics
import threading
import time

from gi.repository import Gio, GLib

ROOT = "org.mpris.MediaPlayer2"
PLAYER = ROOT + ".Player"
PATH = "/org/mpris/MediaPlayer2"
DRIVER = "org.freedesktop.DBus"
DRIVER_PATH = "/org/freedesktop/DBus"
PROPS = "org.freedesktop.DBus.Properties"
V = GLib.Variant


def connect(address):
    flags = Gio.DBusConnectionFlags.AUTHENTICATION_CLIENT | Gio.DBusConnectionFlags.MESSAGE_BUS_CONNECTION
    return Gio.DBusConnection.new_for_address_sync(address, flags, None, None)


def call(bus, name, path, interface, method, args=None):
    return bus.call_sync(name, path, interface, method, args, None,
                         Gio.DBusCallFlags.NONE, 3000, None).unpack()


def sample(source, receiver, count):
    title = f"VOW Next timing source {os.getpid()}"
    name = f"{ROOT}.VOWTiming.p{os.getpid()}"
    events = queue.Queue()
    props = dict(Identity=V("s", title), PlaybackStatus=V("s", "Playing"),
                 CanControl=V("b", True), CanGoNext=V("b", True), CanGoPrevious=V("b", False),
                 CanPlay=V("b", False), CanPause=V("b", False), CanSeek=V("b", False),
                 Metadata=V("a{sv}", {"mpris:trackid": V("o", "/fixture/Timing"),
                                       "xesam:title": V("s", title)}))
    xml = f'<node><interface name="{ROOT}"><property name="Identity" type="s" access="read"/></interface>'
    xml += f'<interface name="{PLAYER}"><method name="Next"/>'
    xml += ''.join(f'<property name="{k}" type="{v.get_type_string()}" access="read"/>'
                   for k, v in props.items() if k != "Identity") + '</interface></node>'

    def delivered(bus, sender, path, interface, method, params, invocation):
        first_receipt = time.monotonic_ns()
        events.put(first_receipt)
        invocation.return_value(None)

    registrations = [
        source.register_object(PATH, interface, delivered, lambda *args: props[args[-1]], None)
        for interface in Gio.DBusNodeInfo.new_for_xml(xml).interfaces
    ]
    result = call(source, DRIVER, DRIVER_PATH, DRIVER, "RequestName", V("(su)", (name, 4)))
    if result != (1,):
        raise RuntimeError("Generated source name already owned")
    loop = GLib.MainLoop()
    dispatcher = threading.Thread(target=loop.run)
    dispatcher.start()
    try:
        deadline = time.monotonic() + 15
        while time.monotonic() < deadline:
            names, = call(receiver, DRIVER, DRIVER_PATH, DRIVER, "ListNames")
            target = None
            for item in names:
                if item.startswith(ROOT + ".VOWRemote."):
                    state, = call(receiver, item, PATH, PROPS, "GetAll", V("(s)", (PLAYER,)))
                    if state["Metadata"].get("xesam:title") == title:
                        target = item
                        break
            if target:
                break
            time.sleep(.03)  # discovery only, outside the measured interval
        else:
            raise RuntimeError("Receiver did not export the generated source")
        rng = random.Random(87483509)
        samples = []
        for _ in range(count):
            time.sleep(rng.uniform(.11, .19))
            start = time.monotonic_ns()
            call(receiver, target, PATH, PLAYER, "Next")
            end = events.get(timeout=3)
            if end < start:
                raise RuntimeError("Duplicate or out-of-order Next")
            samples.append({"issued_ns": start, "received_ns": end})
        durations = sorted((r["received_ns"] - r["issued_ns"]) / 1e6 for r in samples)
        return {"samples": samples, "median_ms": statistics.median(durations),
                "p95_ms": durations[math.ceil(.95 * len(durations)) - 1], "max_ms": durations[-1]}
    finally:
        loop.quit()
        dispatcher.join()
        for registration in registrations:
            source.unregister_object(registration)
        call(source, DRIVER, DRIVER_PATH, DRIVER, "ReleaseName", V("(s)", (name,)))


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("source_bus")
    parser.add_argument("receiver_bus")
    parser.add_argument("--count", default=24, type=int)
    args = parser.parse_args()
    if args.count < 1 or args.source_bus == args.receiver_bus:
        parser.error("Provide two distinct private buses and a positive sample count")
    print(json.dumps(sample(connect(args.source_bus), connect(args.receiver_bus), args.count), indent=2))
