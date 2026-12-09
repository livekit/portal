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

from test_recorder import MemorySink

from livekit.portal import TimeSyncSource

from .conftest import FOREVER_MS, H, W, frame, group, pump, schema, video


ROBOT = schema(
    [group("arm", {"j": "f32", "grip": "bool"}, rate=50)],
    [group("arm", {"a": "f32"}, rate=50, max_age_ms=FOREVER_MS)],
    telemetry=[{"name": "battery", "dtype": "f32"}],
    videos=[video("cam")],
    views=[],
)
KINDS = {"state", "frame", "action", "telemetry", "keypoint", "metrics"}


def _first(sink: MemorySink, kind: str) -> tuple:
    return next(c[1:] for c in sink.calls if c[0] == kind)


async def test_an_observer_records_everything_it_hears(pair):
    pair.schema = ROBOT
    await pair.start()
    observer = await pair.observer("recorder", action_subscription="active")
    sink = MemorySink()
    observer.record_to(sink, metrics_interval_s=0.2)
    assert observer.get_metrics().observer.recording is True

    def tick():
        pair.robot.send_state({"j": 1.0, "grip": True})
        pair.robot.send_video_frame("cam", frame())
        pair.robot.send_telemetry({"battery": 0.5})
        pair.operator.send_action({"a": 2.0})

    await pair.operator.send_keypoint("recording", {"task_description": "stack"})
    assert await pump(tick, lambda: set(sink.names(without_metrics=False)) >= KINDS, timeout_s=20)
    await observer.disconnect()

    names = sink.names()
    assert names[0] == "open" and names[-1] == "close"
    (info,) = _first(sink, "open")
    assert (info.session, info.identity) == (pair.room, "recorder")
    assert (info.schema, info.raw_schema) == (pair.robot.get_schema(), pair.robot.get_raw_schema())
    assert info.time_sync_source == TimeSyncSource.PORTAL
    (state,) = _first(sink, "state")
    assert (state.group, state.values) == ("arm", {"j": 1.0, "grip": True})
    track, picture = _first(sink, "frame")
    assert (track, picture.width, picture.height) == ("cam", W, H)
    (action,) = _first(sink, "action")
    assert (action.group, action.sender, action.active, action.values) == ("arm", "operator", True, {"a": 2.0})
    (keypoint,) = _first(sink, "keypoint")
    assert (keypoint.type, keypoint.sender) == ("recording", "operator")
    (telemetry,) = _first(sink, "telemetry")
    assert (telemetry.sender, telemetry.values) == ("robot", {"battery": 0.5})
    assert observer.get_metrics().observer.recording is False
