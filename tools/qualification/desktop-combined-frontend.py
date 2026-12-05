#!/usr/bin/python3
"""Exercise the exact combined ELF against a synthetic private frontend fixture."""

import copy
import hashlib
import json
import os
from pathlib import Path
import runpy
import signal
import stat
import sys
import time

WORK = Path("/workspace/scratch")
BUILD = WORK / "vow-combined-desktop-normal-01"
FRONTEND = WORK / "vow-trackless-timeline-release-source-01/qualify-frontend.py"
FRONTEND_SHA = "5475948729e2b645770b32cb64ab7d2d0b70bbbc0174ba977d7041468c751095"
RECEIPT_SHA = "00c1dc0d5a58905c362f34510e5c2053d4e7405a07a0c6f9002894e712b53cef"
RUNNER_SHA = "2d871bdc116eaab51bb269b229f1b384ea17a38cfd724f925308a967883a6650"
ELF_SHA = "1a421ca9def21670173669ff5b4ce6a8856b3b1ed944af9857a5980ec7e77745"
ELF_BYTES = 9_820_496
COMMIT = "587795254ae9d539a35574ab316483aa6e218950"
TREE = "2f90018e1e07f81f38283d64a4ebc1831a4b8c29"
EVIDENCE_LIMIT = 8 * 1024 * 1024
ANSI_LIMIT = 3 * 1024 * 1024
HARD_MEMORY = 8_160_437_862

if hashlib.sha256(FRONTEND.read_bytes()).hexdigest() != FRONTEND_SHA:
    raise RuntimeError("reviewed frontend helper identity")
old = runpy.run_path(str(FRONTEND))
base, require, Hold = old["base"], old["require"], old["Hold"]
require(old["PILOT_SHA"] == "07e460b9113553c138069a1e069cba125724605bd2165a27e9f1136f20792ad7",
        "reviewed pilot identity")
require(base["HARD_MEMORY"] == HARD_MEMORY, "reviewed hard memory ceiling")

FIRST = {"name": "fixture-sink-one", "label": "Fixture One", "kind": "Monitor", "is_default": True}
SECOND = {"name": "fixture-sink-two", "label": "Fixture Two", "kind": "Monitor", "is_default": False}
ONE_TITLE = "Desktop · Fixture One (default)"
TWO_TITLE = "Desktop · Fixture Two"
LIVE_PEER = {"id": "pilot-phone", "name": "Fixture Phone", "kind": "Android"}
SAVED_PEER = {"id": "fixture-saved", "name": "Fixture Saved", "kind": "Android"}
OTHER_PEER = {"id": "fixture-other", "name": "Fixture Other", "kind": "Android"}
LIVE_COMMAND = {"SetPeerInput": {"peer_id": LIVE_PEER["id"], "name": None, "duplex": True}}
SAVED_COMMAND = {"SetSavedPeerAudio": {"peer_id": SAVED_PEER["id"],
                                    "edit": {"Source": {"name": SECOND["name"], "duplex": True}}}}


def released_elf():
    base["private_dir"](BUILD)
    receipt = BUILD / "result.json"
    with os.fdopen(os.open(receipt, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK), "rb") as file:
        before = os.fstat(file.fileno())
        require(stat.S_ISREG(before.st_mode) and stat.S_IMODE(before.st_mode) == 0o600
                and before.st_uid == os.getuid() and before.st_nlink == 1, "combined_receipt_file")
        data = file.read(131_073)
        require(len(data) == before.st_size <= 131_072 and hashlib.sha256(data).hexdigest() == RECEIPT_SHA
                and base["identity"](before) == base["identity"](os.fstat(file.fileno()))
                and base["identity"](before) == base["identity"](receipt.lstat()), "combined_receipt_identity")
    release = json.loads(data, object_pairs_hook=base["unique_fields"])
    require(release["status"] == "pass" and release["phase"] == "complete"
            and release["native_commit"] == COMMIT and release["native_tree"] == TREE
            and release["runner_sha256"] == RUNNER_SHA and release["temporary_inputs_retired"]
            and release["desktop_process"]["returncode"] == release["core_process"]["returncode"] == 0,
            "combined_build_scope")
    elf = release["desktop_elf"]
    executable = BUILD / "output/airbridge_desktop"
    require(elf["path"] == str(executable) and elf["mode"] == 0o700
            and elf["bytes"] == ELF_BYTES and elf["sha256"] == ELF_SHA, "combined_elf_receipt")
    info = executable.lstat()
    require(stat.S_ISREG(info.st_mode) and stat.S_IMODE(info.st_mode) == 0o700
            and info.st_dev == 27 and info.st_ino == elf["ino"] and info.st_size == ELF_BYTES
            and info.st_uid == os.getuid() and info.st_nlink == 1, "combined_elf_identity")
    # The build receipt pins inode, size and digest. The retained staging helper
    # compares this mtime plus those pins across the full private copy.
    return {**elf, "dev": info.st_dev, "mtime_ns": info.st_mtime_ns}


def snapshots(healthy):
    live_send = copy.deepcopy(healthy)
    live_send["devices"].update(captures=[FIRST, SECOND], vow_has_playback=False, vow_monitor_available=False)
    live_send.update(capture=SECOND["name"], duplex_capture=FIRST["name"])
    live_duplex = copy.deepcopy(live_send)
    live_duplex["direction"] = "Duplex"
    live_applied = copy.deepcopy(live_duplex)
    live_applied["duplex_capture"] = None
    live_reordered = copy.deepcopy(live_applied)
    live_reordered["devices"]["captures"].reverse()
    saved_send = copy.deepcopy(live_applied)
    saved_send.update(direction="Receive", live=None, selected=None, capture=None, duplex_capture=None,
                      peers=[SAVED_PEER, OTHER_PEER], known_peers=[SAVED_PEER, OTHER_PEER],
                      saved_audio={SAVED_PEER["id"]: {"direction": "Send", "capture": FIRST["name"],
                                                    "duplex_capture": FIRST["name"]}})
    saved_duplex = copy.deepcopy(saved_send)
    saved_duplex["peers"].reverse()
    saved_duplex["saved_audio"][SAVED_PEER["id"]].update(direction="Duplex", capture=SECOND["name"])
    saved_applied = copy.deepcopy(saved_duplex)
    saved_applied["saved_audio"][SAVED_PEER["id"]]["duplex_capture"] = SECOND["name"]
    saved_invalid = copy.deepcopy(saved_applied)
    saved_invalid["devices"]["captures"].reverse()
    return {"live_send": live_send, "live_duplex": live_duplex, "live_applied": live_applied,
            "live_reordered": live_reordered, "saved_send": saved_send, "saved_duplex": saved_duplex,
            "saved_applied": saved_applied, "saved_invalid": saved_invalid}


def single_cpu():
    affinity = os.sched_getaffinity(0)
    require(len(affinity) == 1, "one_cpu_required")
    return next(iter(affinity))


class CombinedPilot(old["StablePilot"]):
    def __init__(self, root, limits, evidence, stage):
        super().__init__(root, limits, evidence, stage)
        self.states.update(snapshots(self.states["healthy"]))
        self.armed_picker = None
        self.picker_started = False
        self.cpu = single_cpu()
        self.evidence["affinity_cpu"] = self.cpu
        self.evidence["picker_scope"] = "rendered frontend and exact synthetic IPC; no device or daemon persistence"

    def affinity_bookend(self, label):
        require(single_cpu() == self.cpu and os.sched_getaffinity(self.proc.pid) == {self.cpu},
                "frontend_affinity_changed")
        self.note("affinity", label=label, cpu=self.cpu)

    def open(self):
        super().open()
        self.affinity_bookend("start")

    def request(self, conn, tx):
        if not self.picker_started:
            return super().request(conn, tx)
        # Keep pilot05 framing and recording for picker phases. Only a
        # specifically armed command can advance the synthetic snapshot.
        header = base["HEADER"]
        try:
            data = conn.recv(4105 - len(tx.data))
        except ConnectionResetError:
            if not (self.closing and not tx.data and self.proc.poll() is not None):
                raise
            data = b""
        if not data and not tx.data and self.closing and self.proc.poll() is not None:
            self.note("empty_connection_at_exit")
            self.close_connection(conn)
            return
        require(bool(data), "picker_ipc_request_eof")
        tx.data.extend(data)
        if len(tx.data) < header.size:
            return
        tag, length = header.unpack(tx.data[:header.size])
        require(tag == b"VOWA" and 0 < length <= 4096 and len(tx.data) <= header.size + length,
                "picker_ipc_request_frame")
        if len(tx.data) != header.size + length:
            return
        require(self.requests < base["MAX_IPC"], "picker_ipc_transcript_budget")
        self.requests += 1
        request = json.loads(tx.data[header.size:], object_pairs_hook=base["unique_fields"])
        is_status = request == "Status"
        require(is_status or (type(request) is dict and set(request) == {"Action"}), "picker_ipc_request_shape")
        tx.record = {"event": "ipc_request", "ms": self.age(), "phase": self.phase,
                     "kind": "Status" if is_status else "Action"}
        self.events.append(tx.record)
        if not is_status:
            action = request["Action"]
            tx.record["action"] = action
            self.actions.append(action)
            require(self.armed_picker is not None, "unarmed_picker_ipc_action")
            expected, response_phase = self.armed_picker
            # Compare encodings so JSON booleans cannot pass as integers.
            require(json.dumps(action, sort_keys=True) == json.dumps(expected, sort_keys=True),
                    "unexpected_picker_ipc_action")
            self.armed_picker = None
            self.phase = response_phase
        payload = json.dumps({"State": self.states[self.phase]}, separators=(",", ":")).encode()
        require(0 < len(payload) <= 1048576, "picker_ipc_reply_frame")
        tx.record["response_phase"] = self.phase
        tx.reply = memoryview(header.pack(b"VOWA", len(payload)) + payload)
        self.selector.modify(conn, base["selectors"].EVENT_WRITE, "ipc")

    def input(self, label, key):
        self.note("input", kind=label)
        self.key(key)

    def pointer(self, label, xy):
        self.note("input", kind=label, cell=xy)
        self.click(xy)

    def set_phase(self, phase):
        require(self.armed_picker is None, "transition_with_armed_action")
        self.phase = phase
        self.note("phase", phase=phase)

    def status_bookend(self, label, phase):
        start = len(self.events)
        self.until(lambda: sum(
            event.get("kind") == "Status" and event.get("response_phase") == phase
            and "answered_ms" in event for event in self.events[start:]
        ) >= 2, label + "_status_deadline")
        self.note("status_bookend", label=label, phase=phase, completed=self.completed_status)

    def sheet(self, title):
        matches = [
            (y, row.index("╭"), row.rindex("╮"))
            for y, row in enumerate(self.screen.display)
            if "╭" in row and "╮" in row and f" {title} " in row
        ]
        require(len(matches) == 1, f"sheet_{title}_header")
        return matches[0]

    def controls(self, peer):
        _, left, right = self.sheet("Audio controls")
        require("Enter Apply" not in self.text() and peer["name"] in self.text()
                and "Send local audio" in self.text() and "Play peer audio" in self.text(),
                "audio_controls_target")
        return {"peer": peer["name"], "left": left, "right": right}

    def audio_button(self, peer):
        matches = []
        for y, row in enumerate(self.screen.display):
            if peer["name"] in row:
                matches.extend((x, y) for x in range(base["WIDTH"]) if self.screen.buffer[y][x].data == "≡")
        require(len(matches) == 1, "peer_audio_button_identity")
        return matches[0]

    def source_setting(self, peer):
        self.controls(peer)
        matches = [(row.index("Source"), y) for y, row in enumerate(self.screen.display)
                   if row.strip().strip("│").strip().removeprefix("› ").startswith("Source ")]
        require(len(matches) == 1, "source_setting_hit")
        return matches[0]

    def applied_source(self, peer, expected):
        fields = self.controls(peer)
        x, y = self.source_setting(peer)
        # The 88-column peer sheet uses the wide setting layout. Its value
        # starts 24 columns after the label's first character.
        value = self.screen.display[y][x + 24:fields["right"]].strip()
        require(value == expected, "applied_source_label")
        return {**fields, "source_value": value, "source_cell": [x, y]}

    def picker(self, current, highlighted, detail):
        head, left, right = self.sheet("Source")
        require("Enter Apply" in self.text(), "source_picker_footer")
        choices, details = [], []
        for y in range(head + 1, base["HEIGHT"] - 1):
            cells = self.screen.buffer[y]
            if cells[left].data == "╰" and cells[right].data == "╯":
                break
            row = "".join(cells[x].data for x in range(left + 2, right - 1)).rstrip()
            if row.startswith("    "):
                details.append(row.strip())
                continue
            row = row.strip()
            selected = row.startswith("› ")
            name = row.removeprefix("› ")
            is_current = name.endswith("  ✓ Current")
            name = name.removesuffix("  ✓ Current")
            if name:
                choices.append((name, y, selected, is_current))
        require([row[0] for row in choices] == ["Auto", ONE_TITLE, TWO_TITLE], "picker_choice_order")
        require(details == [detail], "picker_auto_detail")
        require([row[0] for row in choices if row[2]] == [highlighted], "picker_highlight")
        require([row[0] for row in choices if row[3]] == [current], "picker_current_marker")
        return {"rows": {label: row for label, row, _, _ in choices}, "left": left, "right": right,
                "current": current, "highlighted": highlighted, "auto_detail": detail}

    def help_visible(self):
        return "Tab / ↑ / ↓ move" in self.text() and "Move pointer to select" in self.text()

    def help_barrier(self, label, peer, phase, expected_count):
        self.input(label + "_help", b"?")
        self.until(self.help_visible, label + "_help_deadline")
        self.frame(label + "_help")
        self.input(label + "_return", b"\x1b")
        self.observe_frame(label + "_return", lambda: self.controls(peer))
        self.status_bookend(label, phase)
        require(len(self.actions) == expected_count, label + "_action_count")

    def acknowledge(self, label, action, next_phase):
        self.until(lambda: any(event.get("action") == action and "answered_ms" in event
                               for event in self.events), label + "_ack_deadline")
        require(self.armed_picker is None and self.phase == next_phase, label + "_ack_phase")

    def scenario(self):
        super().scenario()
        self.picker_started = True
        self.set_phase("live_send")
        self.status_bookend("live_send", "live_send")
        self.until(lambda: any(LIVE_PEER["name"] in row and "≡" in row for row in self.screen.display),
                   "live_peer_hit_deadline")
        self.pointer("live_audio_controls", self.audio_button(LIVE_PEER))
        self.observe_frame("live_audio_panel", lambda: self.controls(LIVE_PEER))
        self.pointer("live_source_open", self.source_setting(LIVE_PEER))
        self.observe_frame("live_send_picker", lambda: self.picker(TWO_TITLE, TWO_TITLE, ONE_TITLE))
        self.set_phase("live_duplex")
        self.status_bookend("live_duplex", "live_duplex")
        refreshed = self.observe_frame("live_duplex_picker", lambda: self.picker(ONE_TITLE, TWO_TITLE, TWO_TITLE))
        self.armed_picker = (LIVE_COMMAND, "live_applied")
        self.pointer("apply_live_auto", (refreshed["left"] + 4, refreshed["rows"]["Auto"]))
        self.acknowledge("live_auto", LIVE_COMMAND, "live_applied")
        self.observe_frame("live_applied", lambda: self.applied_source(LIVE_PEER, "Auto"))
        self.status_bookend("live_applied_before_reopen", "live_applied")

        self.pointer("live_source_reopen", self.applied_source(LIVE_PEER, "Auto")["source_cell"])
        before = self.observe_frame("live_reorder_before", lambda: self.picker("Auto", "Auto", TWO_TITLE))
        stale_x, stale_y = before["right"] - 3, before["rows"][TWO_TITLE]
        self.set_phase("live_reordered")
        self.status_bookend("live_reordered", "live_reordered")
        self.observe_frame("live_reorder_dismissed", lambda: self.controls(LIVE_PEER))
        self.set_phase("live_applied")
        self.status_bookend("live_sources_restored", "live_applied")
        after = self.observe_frame("live_restore_without_picker", lambda: self.controls(LIVE_PEER))
        require(stale_x > after["right"] and stale_y < base["HEIGHT"] - 2
                and self.screen.buffer[stale_y][stale_x].data == " ", "old_choice_coordinate_not_inert")
        self.pointer("safe_old_choice_coordinate", (stale_x, stale_y))
        self.help_barrier("old_coordinate_fifo", LIVE_PEER, "live_applied", 2)

        self.input("return_to_live_home", b"\x1b")
        self.until(lambda: any(LIVE_PEER["name"] in row and "≡" in row for row in self.screen.display),
                   "return_to_live_home_deadline")
        self.set_phase("saved_send")
        self.status_bookend("saved_send", "saved_send")
        self.until(lambda: any(SAVED_PEER["name"] in row and "≡" in row for row in self.screen.display),
                   "saved_peer_hit_deadline")
        self.pointer("saved_audio_controls", self.audio_button(SAVED_PEER))
        self.observe_frame("saved_audio_panel", lambda: self.controls(SAVED_PEER))
        self.pointer("saved_source_open", self.source_setting(SAVED_PEER))
        self.observe_frame("saved_send_picker", lambda: self.picker(ONE_TITLE, ONE_TITLE, ONE_TITLE))
        self.input("saved_highlight_second", b"\x1b[B")
        self.observe_frame("saved_second_highlighted", lambda: self.picker(ONE_TITLE, TWO_TITLE, ONE_TITLE))
        self.input("saved_open_help", b"?")
        self.until(self.help_visible, "saved_help_deadline")
        self.frame("saved_help_before_refresh")
        self.set_phase("saved_duplex")
        self.status_bookend("saved_duplex_while_help", "saved_duplex")
        require(self.help_visible(), "saved_help_closed_during_snapshot")
        self.input("saved_return_from_help", b"\x1b")
        self.observe_frame("saved_duplex_picker", lambda: self.picker(ONE_TITLE, TWO_TITLE, TWO_TITLE))
        self.armed_picker = (SAVED_COMMAND, "saved_applied")
        self.input("apply_saved_second", b"\r")
        self.acknowledge("saved_second", SAVED_COMMAND, "saved_applied")
        self.observe_frame("saved_applied", lambda: self.applied_source(SAVED_PEER, TWO_TITLE))
        self.status_bookend("saved_applied_before_reopen", "saved_applied")

        self.pointer("saved_source_reopen", self.applied_source(SAVED_PEER, TWO_TITLE)["source_cell"])
        self.observe_frame("saved_reordered_before", lambda: self.picker(TWO_TITLE, TWO_TITLE, TWO_TITLE))
        self.input("saved_invalidation_help", b"?")
        self.until(self.help_visible, "saved_invalidation_help_deadline")
        self.set_phase("saved_invalid")
        self.status_bookend("saved_source_reorder_while_help", "saved_invalid")
        require(self.help_visible(), "saved_help_closed_during_invalidation")
        self.set_phase("saved_applied")
        self.status_bookend("saved_sources_restored_while_help", "saved_applied")
        require(self.help_visible(), "saved_help_closed_during_restore")
        self.input("saved_invalidated_return", b"\x1b")
        self.observe_frame("saved_invalidated_help_return", lambda: self.controls(SAVED_PEER))
        self.help_barrier("saved_invalidated_fifo", SAVED_PEER, "saved_applied", 3)
        require(self.actions == [base["EXPECTED"], LIVE_COMMAND, SAVED_COMMAND], "combined_actions_final")

    def normal_eof(self):
        self.affinity_bookend("before_eof")
        self.closing = True
        self.input("quit", b"q")
        deadline = min(self.limits.deadline, time.monotonic() + 2.0)
        idle = 0
        while idle < 2:
            require(time.monotonic() < deadline, "terminal_drain_deadline")
            events = self.step()
            drained = self.proc.poll() is not None and self.pty_eof and not self.clients
            idle = idle + 1 if drained and not events else 0
        require(self.proc.returncode == 0 and self.actions == [base["EXPECTED"], LIVE_COMMAND, SAVED_COMMAND],
                "combined_terminal_eof_or_actions")
        require(single_cpu() == self.cpu and not self.evidence.get("ansi_truncated"), "combined_terminal_capture")
        self.note("eof", exit_code=self.proc.returncode, actions=len(self.actions))
        ctl = self.root / "systemctl.log"
        require(ctl.stat().st_size <= 4096, "service_stub_log_budget")
        calls = ctl.read_bytes().splitlines()
        require(bool(calls) and all(call == b"masked-show" for call in calls), "service_stub_scope")
        self.evidence["masked_service_reads"] = len(calls)


def main():
    os.umask(0o077)
    here = str(Path(__file__).resolve())
    worker = old["worker_main"]
    worker.__globals__.update(__file__=here, BUILD=BUILD, RELEASE_RECEIPT_SHA=RECEIPT_SHA,
                              RELEASE_ELF_SHA=ELF_SHA, RELEASE_ELF_BYTES=ELF_BYTES, COMMIT=COMMIT,
                              released_elf=released_elf, StablePilot=CombinedPilot)
    base["supervisor"].__globals__.update(__file__=here, SHM=WORK, SHM_FLOOR=old["DISK_FLOOR"],
                                          Limits=old["DiskLimits"], EVIDENCE_LIMIT=EVIDENCE_LIMIT,
                                          ANSI_LIMIT=ANSI_LIMIT)
    # The retained worker and copy still look up the base budget through this mapping.
    base["EVIDENCE_LIMIT"] = EVIDENCE_LIMIT
    signal.signal(signal.SIGTERM, base["interrupt"])
    signal.signal(signal.SIGINT, base["interrupt"])
    if len(sys.argv) == 3 and sys.argv[1] == "--worker":
        single_cpu()
        return worker(Path(sys.argv[2]))
    require(len(sys.argv) == 2 and len(sys.argv[1]) <= 72 and WORK.stat().st_dev == 27,
            "ordinary_disk_evidence_scope")
    allowed = os.sched_getaffinity(0)
    require(bool(allowed), "one_cpu_unavailable")
    cpu = min(allowed)
    os.sched_setaffinity(0, {cpu})
    require(single_cpu() == cpu, "supervisor_affinity_start")
    released_elf()
    status = base["supervisor"](sys.argv[1])
    require(single_cpu() == cpu, "supervisor_affinity_end")
    return status


if __name__ == "__main__":
    try:
        raise SystemExit(main())
    except Hold as error:
        print(json.dumps({"outcome": "hold", "reason": str(error)}, sort_keys=True), flush=True)
        raise SystemExit(1) from None
