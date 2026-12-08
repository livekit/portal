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

import asyncio

import pytest
from test_recorder import MemorySink

from livekit.portal import Operator, TimeSyncSource

from .conftest import frame, group, identities, pump, schema, video, wait_for, FOREVER_MS, H, W

pytestmark = pytest.mark.asyncio

SKEW_US = 5_000_000
ROBOT = schema(
    [group("arm", {"j": "f32", "grip": "bool"}, rate=50), group("base", {"vx": "f64"}, rate=10)],
    [group("arm", {"a": "f32"}, rate=50, max_age_ms=FOREVER_MS)],
    telemetry=[{"name": "battery", "dtype": "f32"}],
    videos=[video("cam")],
    views=[],
)


async def _session(pair, seconds: float = 1.0, shadow=None) -> None:
    i = 0

    def tick():
        nonlocal i
        i += 1
        pair.robot.send_state({"j": float(i), "grip": i % 2 == 0, "vx": float(i)})
        pair.robot.send_video_frame("cam", frame())
        pair.robot.send_telemetry({"battery": 0.5})
        pair.operator.send_action({"a": float(i)})
        if shadow is not None:
            shadow.send_action({"a": -1.0})

    await pump(tick, lambda: False, timeout_s=seconds)


def _by_kind(sink: MemorySink, kind: str) -> list:
    return [c[1:] for c in sink.calls if c[0] == kind]


async def test_observer_records_a_session(pair):
    pair.schema = ROBOT
    await pair.start()
    observer = await pair.observer("recorder", action_subscription="active")
    assert await wait_for(lambda: observer.get_active_operator() == "operator")
    sink = MemorySink()
    observer.record_to(sink, metrics_interval_s=0.2)
    assert observer.get_metrics().observer.recording is True

    assert await pair.operator.send_keypoint("recording", {"task_description": "stack"}) == ["recorder"]
    await _session(pair, seconds=1.5)
    await pair.operator.send_keypoint("idle")
    assert await wait_for(lambda: sink.names().count("keypoint") == 2)
    await observer.disconnect()

    names = sink.names()
    assert names[0] == "open" and names[-1] == "close"
    (info,) = _by_kind(sink, "open")[0]
    assert (info.session, info.identity) == (pair.room, "recorder")
    assert info.schema == pair.robot.get_schema()
    assert info.raw_schema == pair.robot.get_raw_schema()
    assert info.time_sync_source == TimeSyncSource.PORTAL

    states = [s for (s,) in _by_kind(sink, "state")]
    arm = [s for s in states if s.group == "arm"]
    base = [s for s in states if s.group == "base"]
    assert len(arm) >= 30 and 5 <= len(base) <= 20 and len(arm) + len(base) == len(states)
    assert all(type(s.values["grip"]) is bool and set(s.values) == {"j", "grip"} for s in arm)
    for series in (arm, base):
        stamps = [s.timestamp_us for s in series]
        assert stamps == sorted(set(stamps))

    frames = _by_kind(sink, "frame")
    assert len(frames) >= 15
    assert all(track == "cam" and (f.width, f.height) == (W, H) for track, f in frames)
    actions = [a for (a,) in _by_kind(sink, "action")]
    assert len(actions) >= 20
    assert {(a.group, a.sender, a.active) for a in actions} == {("arm", "operator", True)}
    assert [(k.type, k.sender) for (k,) in _by_kind(sink, "keypoint")] == [
        ("recording", "operator"), ("idle", "operator"),
    ]
    telemetry = {(t.sender, t.values["battery"]) for (t,) in _by_kind(sink, "telemetry")}
    assert telemetry == {("robot", 0.5)}
    assert len(_by_kind(sink, "metrics")) >= 2

    m = observer.get_metrics().observer
    assert m.recording is False and m.frames_dropped == 0


@pytest.mark.parametrize("subscription", ["none", "all"])
async def test_recorded_actions_follow_the_subscription(pair, subscription):
    pair.schema = ROBOT
    await pair.start()
    shadow = await pair.add(Operator(), "shadow")
    observer = await pair.observer("recorder", action_subscription=subscription)
    assert await wait_for(lambda: len(identities(observer.get_operator_participants())) == 2)
    sink = MemorySink()
    observer.record_to(sink, metrics_interval_s=None)
    await _session(pair, seconds=1.0, shadow=shadow)
    await observer.disconnect()

    seen = {(a.sender, a.active) for (a,) in _by_kind(sink, "action")}
    expected = set() if subscription == "none" else {("operator", True), ("shadow", False)}
    assert seen == expected
    assert sink.names().count("state") > 0


async def test_recording_can_stop_and_start_again(pair):
    pair.schema = ROBOT
    await pair.start()
    observer = await pair.observer("recorder")
    first, second = MemorySink(), MemorySink()
    observer.record_to(first, metrics_interval_s=None)
    with pytest.raises(RuntimeError, match="already recording"):
        observer.record_to(second)
    await _session(pair, seconds=0.5)
    observer.stop_recording()
    assert first.names()[-1] == "close" and first.names().count("state") > 0

    await _session(pair, seconds=0.3)
    written = len(first.calls)
    observer.record_to(second, metrics_interval_s=None)
    await _session(pair, seconds=0.5)
    await observer.disconnect()
    assert len(first.calls) == written
    assert second.names()[0] == "open" and second.names()[-1] == "close"
    assert second.names().count("state") > 0


async def test_recording_puts_every_peer_on_the_robot_clock(pair):
    pair.schema = ROBOT
    pair.robot_kwargs = {"_clock_skew_us": SKEW_US}
    await pair.start()
    observer = await pair.observer("recorder", action_subscription="active")
    sink = MemorySink()
    opened = pair.robot.get_time_us()
    observer.record_to(sink, metrics_interval_s=None)
    await _session(pair, seconds=1.0)
    await observer.send_keypoint("mark")
    closed = pair.robot.get_time_us()
    assert await wait_for(lambda: sink.names().count("keypoint") == 1)
    await observer.disconnect()

    slack = 200_000
    (info,) = _by_kind(sink, "open")[0]
    assert abs(info.started_at_us - opened) < slack
    stamps = (
        [s.timestamp_us for (s,) in _by_kind(sink, "state")]
        + [a.timestamp_us for (a,) in _by_kind(sink, "action")]
        + [f.timestamp_us for _, f in _by_kind(sink, "frame")]
        + [k.timestamp_us for (k,) in _by_kind(sink, "keypoint")]
    )
    assert len(_by_kind(sink, "action")) > 0
    assert opened - slack <= min(stamps) and max(stamps) <= closed + slack


async def test_a_session_recorded_to_rrd_converts_to_rows(pair, tmp_path):
    pytest.importorskip("rerun.chunk", reason="needs rerun-sdk>=0.38")
    from test_rrd_sink import _read

    from livekit.portal.convert import EpisodeRule, Selection, read_archive
    from livekit.portal.recording import RrdSink

    pair.schema = schema(
        [group("arm", {"j1": "f32", "j2": "f32"}, rate=50)],
        [group("arm", {"a1": "f32", "a2": "f32"}, rate=50)],
        videos=[video("cam")],
    )
    await pair.start()
    observer = await pair.observer("recorder", action_subscription="active")
    sink = RrdSink(tmp_path)
    observer.record_to(sink, metrics_interval_s=0.2)

    replied = set()

    def tick():
        pair.robot.send_state({"j1": 1.0, "j2": 2.0})
        pair.robot.send_video_frame("cam", frame(200))
        obs = pair.operator.get_observation()
        if obs is not None and obs.timestamp_us not in replied:
            replied.add(obs.timestamp_us)
            pair.operator.send_action({"a1": 3.0, "a2": 4.0}, in_reply_to_ts_us=obs.timestamp_us)

    assert await pump(tick, lambda: len(replied) >= 3, timeout_s=20)
    await pair.operator.send_keypoint("recording", {"task_description": "stack"})
    await pump(tick, lambda: False, timeout_s=1.5)
    await pair.operator.send_keypoint("idle")
    await asyncio.sleep(0.3)
    await observer.disconnect()

    rows = _read(sink.path)
    assert len(rows["/observation/j1"]) >= 30 and len(rows["/observation/cam"]) >= 10
    assert len(rows["/action/operator/a1"]) >= 10
    assert set(rows) >= {"/keypoints/recording", "/keypoints/idle", "/portal/schema"}
    assert any(e.startswith("/metrics/") for e in rows)

    archive = read_archive(sink.path)
    assert (archive.schema.state, archive.schema.action) == (["j1", "j2"], ["a1", "a2"])
    assert archive.schema.cameras == ["cam"]
    (episode,) = archive.episodes(EpisodeRule())
    assert episode.task == "stack"
    dataset = list(archive.rows(episode, Selection()))
    assert len(dataset) >= 10
    for row in dataset:
        assert row.state == {"j1": 1.0, "j2": 2.0} and row.action == {"a1": 3.0, "a2": 4.0}
        assert row.frames["cam"].shape == (H, W, 3)
        # The recorder hears every state, so rows can fall between the
        # observations the operator answered; the action is the newest then.
        assert episode.start_us <= row.timestamp_us <= episode.end_us
