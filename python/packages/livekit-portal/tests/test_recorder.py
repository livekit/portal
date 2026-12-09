# Copyright 2026 LiveKit, Inc.
#
# Licensed under the Apache License, Version 2.0 (the "License");
# you may not use this file except in compliance with the License.
# You may obtain a copy of the License at
#
#     http://www.apache.org/licenses/LICENSE-2.0
#
# Unless required by applicable law or agreed to in writing, software
# distributed under the License is distributed on an "AS IS" BASIS,
# WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
# See the License for the specific language governing permissions and
# limitations under the License.

from __future__ import annotations

import logging
import threading
import time
from types import SimpleNamespace

import pytest

from livekit.portal import Observer, RobotSchema, TimeSyncSource
from livekit.portal import livekit_portal_ffi as ffi
from livekit.portal._recording import Recorder, SessionInfo, _Converters


class MemorySink:
    def __init__(
        self, *, frame_delay_s: float = 0.0, fail_on: str = "", gate: threading.Event | None = None
    ) -> None:
        self.calls: list[tuple] = []
        self.frame_delay_s = frame_delay_s
        # When set, `write_frame` blocks until the event is, like a stuck disk.
        self.gate = gate
        self.fail_on = fail_on
        self.lock = threading.Lock()

    def _record(self, name, *args):
        if name == self.fail_on:
            raise RuntimeError(f"boom in {name}")
        with self.lock:
            self.calls.append((name, *args))

    def open(self, session):
        self._record("open", session)

    def write_state(self, state):
        self._record("state", state)

    def write_frame(self, track, frame):
        time.sleep(self.frame_delay_s)
        if self.gate is not None:
            assert self.gate.wait(timeout=5), "test never released the sink"
        self._record("frame", track, frame)

    def write_frame_dropped(self, track, timestamp_us):
        self._record("frame_dropped", track, timestamp_us)

    def write_action(self, action):
        self._record("action", action)

    def write_keypoint(self, keypoint):
        self._record("keypoint", keypoint)

    def write_metrics(self, metrics):
        self._record("metrics", metrics)

    def write_telemetry(self, telemetry):
        self._record("telemetry", telemetry)

    def close(self):
        self._record("close")

    def names(self, *, without_metrics: bool = True) -> list[str]:
        with self.lock:
            return [c[0] for c in self.calls if not (without_metrics and c[0] == "metrics")]


YAML = "version: 2\nstate:\n  - { name: j, dtype: f32 }  # joint\n"
IDENTITY = _Converters(
    state=lambda x: x,
    action=lambda x: x,
    keypoint=lambda x: x,
    metrics=lambda: "m",
    telemetry=lambda x: x,
)
SESSION = SessionInfo(
    session="room",
    identity="observer",
    schema=RobotSchema.parse(YAML),
    raw_schema=YAML,
    time_sync_source=TimeSyncSource.PORTAL,
    started_at_us=1,
    get_time_us=lambda: 1,
)


def _recorder(sink, **kwargs) -> Recorder:
    kwargs.setdefault("metrics_interval_s", None)
    rec = Recorder(sink, IDENTITY, **kwargs)
    rec.start(SESSION)
    return rec


def test_open_first_close_last_and_order_is_kept():
    sink = MemorySink()
    rec = _recorder(sink)
    rec.enqueue("state", "s1")
    rec.enqueue("frame", ("cam", "f1"))
    rec.enqueue("keypoint", "k1")
    rec.enqueue("action", "a1")
    rec.enqueue("telemetry", "t1")
    rec.stop()
    assert sink.names() == ["open", "state", "frame", "keypoint", "action", "telemetry", "close"]
    assert sink.calls[0][1] is SESSION


def test_sinks_without_write_telemetry_still_record():
    class NoTelemetrySink(MemorySink):
        write_telemetry = None

    sink = NoTelemetrySink()
    rec = _recorder(sink)
    rec.enqueue("telemetry", "t1")
    rec.enqueue("state", "s1")
    rec.stop()
    assert sink.names() == ["open", "state", "close"]


def test_stop_writes_everything_already_queued():
    sink = MemorySink(frame_delay_s=0.01)
    rec = _recorder(sink, max_queued_frames=1000)
    for i in range(50):
        rec.enqueue("frame", ("cam", i))
    rec.stop()
    assert sink.names().count("frame") == 50
    assert sink.names()[-1] == "close"


def test_stuck_sink_drops_only_frames_and_never_blocks_the_receive_path():
    gate = threading.Event()
    sink = MemorySink(gate=gate)
    rec = _recorder(sink, max_queued_frames=4)

    def receive() -> None:
        for i in range(200):
            rec.enqueue("frame", ("cam", SimpleNamespace(timestamp_us=i)))
            rec.enqueue("state", i)
            if i % 20 == 0:
                rec.enqueue("keypoint", i)

    # The sink stays stuck until every record is in: a blocking enqueue never finishes.
    receiving = threading.Thread(target=receive, daemon=True)
    receiving.start()
    receiving.join(timeout=30)
    assert not receiving.is_alive(), "an enqueue waited for the sink"
    dropped = rec.get_metrics().frames_dropped
    gate.set()
    rec.stop()

    assert dropped >= 200 - 4 - 1, "at most the queue and the frame in flight survive"
    names = sink.names()
    assert names.count("state") == 200
    assert names.count("keypoint") == 10
    assert names.count("frame") == 200 - dropped
    seen = [c[2].timestamp_us if c[0] == "frame" else c[2] for c in sink.calls if c[0] in ("frame", "frame_dropped")]
    assert seen == list(range(200))
    assert names.count("frame_dropped") == dropped


def test_a_sink_without_write_frame_dropped_still_drops_quietly(caplog):
    class PlainSink(MemorySink):
        write_frame_dropped = None

    gate = threading.Event()
    sink = PlainSink(gate=gate)
    rec = _recorder(sink, max_queued_frames=2)
    for i in range(50):
        rec.enqueue("frame", ("cam", SimpleNamespace(timestamp_us=i)))
    dropped = rec.get_metrics().frames_dropped
    gate.set()
    rec.stop()

    assert dropped > 0
    assert sink.names().count("frame") == 50 - dropped
    assert not [r for r in caplog.records if r.levelno >= logging.WARNING]


def test_a_failing_write_is_skipped_and_recording_continues(caplog):
    sink = MemorySink(fail_on="state")
    rec = _recorder(sink)
    rec.enqueue("state", 1)
    rec.enqueue("state", 2)
    rec.enqueue("keypoint", "k")
    rec.stop()
    assert sink.names() == ["open", "keypoint", "close"]
    failures = [r for r in caplog.records if "write_state" in r.getMessage()]
    assert len(failures) == 1, "logged once, not per record"


def test_a_failing_open_raises_and_starts_nothing():
    rec = Recorder(MemorySink(fail_on="open"), IDENTITY)
    with pytest.raises(RuntimeError, match="boom in open"):
        rec.start(SESSION)


def test_metrics_are_written_on_the_interval():
    sink = MemorySink()
    rec = _recorder(sink, metrics_interval_s=0.05)
    deadline = time.monotonic() + 30
    while sink.names(without_metrics=False).count("metrics") < 3:
        assert time.monotonic() < deadline, "metrics stopped coming"
        time.sleep(0.01)
    rec.stop()
    assert set(sink.names(without_metrics=False)) == {"open", "metrics", "close"}


def test_nothing_is_accepted_after_stop():
    sink = MemorySink()
    rec = _recorder(sink)
    rec.stop()
    rec.enqueue("state", 1)
    assert sink.names() == ["open", "close"]


def test_observer_records_one_sink_at_a_time():
    obs = Observer()
    obs._on_robot_changed(
        ffi.RobotInfo(
            identity="robot",
            yaml=YAML,
            schema_json=ffi.schema_to_json(YAML),
        )
    )
    try:
        assert obs.get_metrics().observer.recording is False
        with pytest.raises(RuntimeError, match="boom in open"):
            obs.record_to(MemorySink(fail_on="open"))
        assert obs.get_metrics().observer.recording is False
        sink = MemorySink()
        obs.record_to(sink, metrics_interval_s=None)
        assert obs.get_metrics().observer.recording is True
        with pytest.raises(RuntimeError, match="already recording"):
            obs.record_to(MemorySink())
        obs.stop_recording()
        obs.stop_recording()
        assert sink.names() == ["open", "close"]

        # Records reach only the sink being recorded to.
        again = MemorySink()
        obs.record_to(again, metrics_interval_s=None)
        value = [ffi.FieldValue(name="j", value=ffi.Value.FLOAT(0.5))]
        obs._dispatcher.on_state(ffi.State(group="default", values=value, timestamp_us=7))
        obs.stop_recording()
        assert sink.names() == ["open", "close"]
        assert again.names() == ["open", "state", "close"]
        assert (again.calls[1][1].values, again.calls[1][1].timestamp_us) == ({"j": 0.5}, 7)

        info = sink.calls[0][1]
        assert (info.session, info.identity) == ("portal", None)
        assert list(info.schema.state["default"].fields) == ["j"]
        assert "# joint" in info.raw_schema
        assert info.time_sync_source == TimeSyncSource.PORTAL
    finally:
        obs.stop_recording()


def test_max_queued_frames_must_be_positive():
    with pytest.raises(ValueError, match="at least 1"):
        Recorder(MemorySink(), IDENTITY, max_queued_frames=0)
