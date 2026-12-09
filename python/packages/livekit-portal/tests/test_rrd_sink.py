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

import json
import re
import subprocess
import sys

import numpy as np
import pytest

rr = pytest.importorskip("rerun")
pa = pytest.importorskip("pyarrow")
from rerun.chunk import RrdReader  # noqa: E402

from livekit.portal import (  # noqa: E402
    Action,
    Keypoint,
    Operator,
    RobotSchema,
    Source,
    State,
    Telemetry,
    TimeSyncSource,
    VideoFrameData,
)
from livekit.portal._recording import SessionInfo  # noqa: E402
from livekit.portal.recording import RrdSink  # noqa: E402

YAML = """
version: 2
state:
  - group: arm
    rate: 50
    fields: [{ name: shoulder, dtype: f32 }, { name: elbow, dtype: f64 }]   # left arm
  - group: gripper
    rate: 10
    fields: [{ name: closed, dtype: bool }]
action:
  - { name: a, dtype: f32 }
telemetry:
  - { name: power/battery_v, dtype: f32 }
videos:
  - { name: cam, codec: h264 }
"""
US = 1_000_000


def _action(ts: int, reply, sender="teleop", active=True, a=1.0) -> Action:
    return Action(group="default", values={"a": a}, timestamp_us=ts, sender=sender, active=active, in_reply_to_ts_us=reply)


def _read(path) -> dict[str, list[dict]]:
    rows: dict[str, list[dict]] = {}
    for chunk in RrdReader(path).store().stream().to_chunks():
        batch = chunk.to_record_batch()
        # Timestamps come back as integer nanoseconds: Arrow can't turn a
        # nanosecond timestamp into a datetime without pandas.
        cols = {
            name: (col.cast(pa.int64()) if pa.types.is_timestamp(col.type) else col).to_pylist()
            for name, col in zip(batch.schema.names, batch.columns)
        }
        for i in range(batch.num_rows):
            rows.setdefault(str(chunk.entity_path), []).append({k: v[i] for k, v in cols.items()})
    return rows


def _us(row, timeline):
    return row[timeline] // 1_000


SESSION = SessionInfo(
    session="lab room/1",
    identity="recorder",
    schema=RobotSchema.parse(YAML),
    raw_schema=YAML,
    time_sync_source=TimeSyncSource.SYSTEM,
    started_at_us=1_790_000_000 * US,
    get_time_us=lambda: 9 * US,
)


def _record(tmp_path, jpeg_quality=95):
    sink = RrdSink(tmp_path, jpeg_quality=jpeg_quality)
    sink.open(SESSION)
    sink.write_state(State("arm", {"shoulder": 0.5, "elbow": -1.0}, 1 * US))
    sink.write_state(State("gripper", {"closed": True}, 1 * US + 500))
    pixels = np.full((4, 6, 3), 7, dtype=np.uint8)
    sink.write_frame("cam", VideoFrameData(
        width=6, height=4, data=pixels.tobytes(), timestamp_us=1 * US, source=Source.LIVE))
    sink.write_frame_dropped("cam", 1 * US + 33_000)
    sink.write_action(_action(1 * US + 10, reply=1 * US, a=1.0))
    sink.write_action(_action(1 * US + 20, reply=1 * US, a=2.0))
    sink.write_action(_action(1 * US + 30, reply=1 * US, sender="policy", active=False, a=3.0))
    sink.write_action(_action(2 * US, reply=None, a=4.0))
    sink.write_keypoint(Keypoint(type="recording", payload={"task_description": "stack"}, timestamp_us=1 * US, sender="teleop"))
    sink.write_telemetry(
        Telemetry(values={"power/battery_v": 24.5}, timestamp_us=1 * US, sender="robot")
    )
    sink.write_metrics(Operator().get_metrics())
    sink.close()
    return sink.path, _read(sink.path)


def test_file_is_named_after_session_and_start(tmp_path):
    path, _ = _record(tmp_path)
    assert re.fullmatch(r"lab_room_1-\d{8}T\d{12}\.rrd", path.split("/")[-1])
    sinks = [RrdSink(tmp_path), RrdSink(tmp_path)]
    for sink in sinks:
        sink.open(SESSION)
    assert [sink.path for sink in sinks] == [path.replace(".rrd", "-1.rrd"), path.replace(".rrd", "-2.rrd")]
    for sink in sinks:
        sink.close()


def test_schema_records_field_order_and_clock(tmp_path):
    _, rows = _record(tmp_path)
    (row,) = rows["/portal/schema"]
    schema = json.loads(row["TextDocument:text"][0])
    assert [f["name"] for f in schema["state"]] == ["shoulder", "elbow", "closed"]
    assert [f["dtype"] for f in schema["state"]] == ["f32", "f64", "bool"]
    assert schema["action"] == [{"name": "a", "dtype": "f32"}]
    assert schema["state_groups"] == [
        {"name": "arm", "rate": 50.0, "fields": ["shoulder", "elbow"]},
        {"name": "gripper", "rate": 10.0, "fields": ["closed"]},
    ]
    assert schema["action_groups"] == [{"name": "default", "rate": 30.0, "fields": ["a"]}]
    assert schema["robot_schema"] == YAML and "# left arm" in schema["robot_schema"]
    assert schema["video"] == [{"name": "cam", "codec": "h264"}]
    assert schema["telemetry"] == [{"name": "power/battery_v", "dtype": "f32"}]
    assert schema["time_sync_source"] == "system"
    assert schema["recorder"] == "recorder"


def test_state_and_frames_are_on_robot_time(tmp_path):
    _, rows = _record(tmp_path)
    for entity, value in (("/observation/shoulder", 0.5), ("/observation/elbow", -1.0)):
        (row,) = rows[entity]
        assert (_us(row, "robot_time"), row["Scalars:scalars"]) == (1 * US, [value])
    (row,) = rows["/observation/closed"]
    assert (_us(row, "robot_time"), row["Scalars:scalars"]) == (1 * US + 500, [1.0])
    (frame,) = rows["/observation/cam"]
    assert _us(frame, "robot_time") == 1 * US
    assert frame["EncodedImage:media_type"] == ["image/jpeg"]


def test_every_action_survives_on_action_time(tmp_path):
    _, rows = _record(tmp_path)
    teleop = rows["/action/teleop/a"]
    assert [_us(r, "action_time") for r in teleop] == [1 * US + 10, 1 * US + 20, 2 * US]
    assert [_us(r, "robot_time") for r in teleop] == [1 * US, 1 * US, 2 * US]
    assert [r["Scalars:scalars"] for r in teleop] == [[1.0], [2.0], [4.0]]
    (shadow,) = rows["/action_active/policy"]
    assert shadow["Scalars:scalars"] == [0.0]
    assert [r["Scalars:scalars"] for r in rows["/action_active/teleop"]] == [[1.0]] * 3


def test_an_action_field_named_active_keeps_its_own_entity(tmp_path):
    schema = RobotSchema.parse({"version": 2, "action": [{"name": "active", "dtype": "f32"}]})
    sink = RrdSink(tmp_path)
    sink.open(SessionInfo(**{**SESSION.__dict__, "schema": schema}))
    sink.write_action(Action("default", {"active": 5.0}, 1 * US, "teleop", True))
    sink.close()
    rows = _read(sink.path)
    assert [r["Scalars:scalars"] for r in rows["/action/teleop/active"]] == [[5.0]]
    assert [r["Scalars:scalars"] for r in rows["/action_active/teleop"]] == [[1.0]]


def test_keypoints_keep_payload_and_sender(tmp_path):
    _, rows = _record(tmp_path)
    (kp,) = rows["/keypoints/recording"]
    assert _us(kp, "robot_time") == 1 * US
    assert json.loads(kp["payload"][0]) == {"task_description": "stack"}
    assert kp["sender"] == ["teleop"]


def test_dropped_frames_are_marked_on_robot_time(tmp_path):
    _, rows = _record(tmp_path)
    (row,) = rows["/recorder/frames_dropped/cam"]
    assert _us(row, "robot_time") == 1 * US + 33_000


def test_metrics_use_the_observer_clock(tmp_path):
    _, rows = _record(tmp_path)
    offsets = rows["/metrics/time_sync/offset_us"]
    assert [_us(r, "robot_time") for r in offsets] == [9 * US]


def test_quality_zero_stores_raw_pixels(tmp_path):
    _, rows = _record(tmp_path, jpeg_quality=0)
    (frame,) = rows["/observation/cam"]
    assert "Image:buffer" in frame
    assert bytes(frame["Image:buffer"][0]) == bytes([7]) * (4 * 6 * 3)


def test_invalid_quality_is_rejected(tmp_path):
    with pytest.raises(ValueError):
        RrdSink(tmp_path, jpeg_quality=101)


def test_recording_module_imports_without_rerun():
    code = (
        "import sys; sys.modules['rerun'] = None\n"
        "import livekit.portal.recording as r\n"
        "try:\n"
        "    r.RrdSink\n"
        "except ImportError as e:\n"
        "    print('ImportError:', e)\n"
    )
    out = subprocess.run([sys.executable, "-c", code], capture_output=True, text=True, check=True).stdout
    assert "livekit-portal[rerun]" in out


def test_telemetry_nests_under_its_sender(tmp_path):
    _, rows = _record(tmp_path)
    (row,) = rows["/telemetry/robot/power/battery_v"]
    assert (_us(row, "robot_time"), row["Scalars:scalars"]) == (1 * US, [24.5])
