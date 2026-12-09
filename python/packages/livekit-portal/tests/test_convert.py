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

import numpy as np
import pytest

pytest.importorskip("rerun.chunk", reason="needs rerun-sdk>=0.38")

from livekit.portal import (  # noqa: E402
    Action,
    Keypoint,
    RobotSchema,
    Source,
    State,
    TimeSyncSource,
    VideoFrameData,
)
from livekit.portal._cli import main  # noqa: E402
from livekit.portal._recording import SessionInfo  # noqa: E402
from livekit.portal.convert import EpisodeRule, Selection, read_archive  # noqa: E402
from livekit.portal.recording import RrdSink  # noqa: E402

US = 1_000_000
TICK_US = US // 30
BASE_US = 1_790_000_000 * US
# Not alphabetical, so the archive's own order is distinguishable from sorted().
FIELDS = ["shoulder", "elbow", "gripper"]
W, H = 64, 48


def ts(tick: int) -> int:
    return BASE_US + tick * TICK_US


def _session(fields=FIELDS, cameras=("wrist",), stall_behavior="drop") -> SessionInfo:
    f32 = [{"name": n, "dtype": "f32"} for n in fields]
    schema = {
        "version": 2,
        "state": f32,
        "action": [{"name": f"{n}_cmd", "dtype": "f32"} for n in fields],
        "videos": [{"name": c, "codec": "h264", "stall_behavior": stall_behavior} for c in cameras],
    }
    return SessionInfo(
        session="lab",
        identity="recorder",
        schema=RobotSchema.parse(schema),
        raw_schema=json.dumps(schema),
        time_sync_source=TimeSyncSource.PORTAL,
        started_at_us=BASE_US,
        get_time_us=lambda: BASE_US,
    )


def _values(tick: int, fields=FIELDS, suffix="") -> dict:
    return {name + suffix: float(tick * 10 + i) for i, name in enumerate(fields)}


def _commands(tick: int, fields=FIELDS) -> dict:
    return _values(tick, fields, "_cmd")


def _pixel(tick: int) -> int:
    return (100 + tick * 4) % 256


def _record(directory, *, ticks=40, frame_every=2, keypoints=(), jpeg_quality=95,
            fields=FIELDS, cameras=("wrist",), shadow=False, stall_behavior="drop", reply_every=None) -> str:
    """Actions answer the newest frame, or with `reply_every` every that many ticks."""
    sink = RrdSink(directory, jpeg_quality=jpeg_quality)
    sink.open(_session(fields, cameras, stall_behavior))
    for tick in range(ticks):
        sink.write_state(State("default", _values(tick, fields), ts(tick)))
        anchor = tick - tick % frame_every
        if tick == anchor:
            pixels = np.full((H, W, 3), _pixel(tick), dtype=np.uint8)
            for camera in cameras:
                sink.write_frame(camera, VideoFrameData(
                    width=W, height=H, data=pixels.tobytes(), timestamp_us=ts(tick),
                    source=Source.LIVE))
        reply = anchor if reply_every is None else tick - tick % reply_every
        sink.write_action(Action(
            group="default", values=_commands(reply, fields), timestamp_us=ts(tick) + 5_000,
            sender="human", active=True, in_reply_to_ts_us=ts(reply)))
        if shadow:
            sink.write_action(Action(
                group="default", values=_commands(-1, fields), timestamp_us=ts(tick) + 6_000,
                sender="policy", active=False, in_reply_to_ts_us=ts(anchor)))
    for tick, type_, payload in keypoints:
        sink.write_keypoint(Keypoint(type=type_, payload=payload, timestamp_us=ts(tick), sender="orchestrator"))
    sink.close()
    return sink.path


TAKES = [
    (4, "recording", {"task_description": "pick"}),
    (13, "idle", {}),
    (20, "recording", {"task_description": "place"}),
    (31, "idle", {}),
    (32, "recording", {"task_description": "dropped"}),
    (34, "discard", {}),
    (35, "recording", {"task_description": "never closed"}),
]


def test_schema_and_field_order(tmp_path):
    archive = read_archive(_record(tmp_path))
    assert archive.schema.state == FIELDS
    assert archive.schema.action == [f"{n}_cmd" for n in FIELDS]
    assert archive.schema.cameras == ["wrist"]


def test_keypoints_cut_episodes(tmp_path):
    archive = read_archive(_record(tmp_path, keypoints=TAKES))
    episodes = archive.episodes(EpisodeRule())
    assert [(e.task, e.start_us, e.end_us) for e in episodes] == [
        ("pick", ts(4), ts(13)),
        ("place", ts(20), ts(31)),
    ]


def test_no_keypoints_is_one_episode(tmp_path):
    archive = read_archive(_record(tmp_path, ticks=10))
    (episode,) = archive.episodes(EpisodeRule(default_task="demo"))
    assert (episode.task, episode.start_us, episode.end_us) == ("demo", ts(0), ts(9))


@pytest.mark.parametrize("jpeg_quality", [95, 0])
def test_every_observation_is_a_row_with_the_newest_of_each_stream(tmp_path, jpeg_quality):
    archive = read_archive(_record(tmp_path, keypoints=TAKES, jpeg_quality=jpeg_quality))
    assert (archive.schema.view, archive.schema.fps) == ("default", 30)
    episode = archive.episodes(EpisodeRule())[0]
    rows = list(archive.rows(episode, Selection()))
    assert [(r.timestamp_us - BASE_US) // TICK_US for r in rows] == list(range(4, 14))
    for row in rows:
        tick = (row.timestamp_us - BASE_US) // TICK_US
        anchor = tick - tick % 2
        assert row.state == _values(tick)
        assert row.action == _commands(anchor)
        assert row.action_timestamp_us == ts(anchor + 1) + 5_000
        assert row.frames["wrist"].shape == (H, W, 3)
        assert abs(int(row.frames["wrist"].mean()) - _pixel(anchor)) <= 2


def test_inactive_actions_only_by_sender(tmp_path):
    archive = read_archive(_record(tmp_path, ticks=10, shadow=True))
    (episode,) = archive.episodes(EpisodeRule())
    assert archive.senders == ["human", "policy"]
    assert {r.sender for r in archive.rows(episode, Selection())} == {"human"}
    shadow = list(archive.rows(episode, Selection(sender="policy")))
    assert len(shadow) == 10
    assert all(not r.active for r in shadow)


def test_a_stale_camera_falls_to_its_stall_behavior(tmp_path):
    # A frame every 6 ticks; a video waits two periods, 2 ticks, by default.
    for stall_behavior, ticks, pixels in [
        ("drop", [0, 1, 2, 6, 7, 8], {0: _pixel(0), 2: _pixel(0), 6: _pixel(6), 8: _pixel(6)}),
        ("hold", list(range(10)), {3: _pixel(0), 9: _pixel(6)}),
        ("omit", list(range(10)), {2: _pixel(0), 3: 0, 5: 0, 6: _pixel(6), 9: 0}),
    ]:
        path = _record(tmp_path / stall_behavior, ticks=10, frame_every=6, stall_behavior=stall_behavior, reply_every=1)
        archive = read_archive(path)
        (episode,) = archive.episodes(EpisodeRule())
        rows = {(r.timestamp_us - BASE_US) // TICK_US: r for r in archive.rows(episode, Selection())}
        assert list(rows) == ticks, stall_behavior
        for tick, pixel in pixels.items():
            assert abs(int(rows[tick].frames["wrist"].mean()) - pixel) <= 2, (stall_behavior, tick)


def test_an_archive_with_no_view_says_what_to_name(tmp_path):
    info = _session()
    schema = {**json.loads(info.raw_schema), "views": []}
    sink = RrdSink(tmp_path)
    sink.open(SessionInfo(**{**info.__dict__, "schema": RobotSchema.parse(schema), "raw_schema": json.dumps(schema)}))
    sink.close()
    with pytest.raises(ValueError, match=r"declares no views; name a state group or camera.*\['default', 'wrist'\]"):
        read_archive(sink.path)
    assert read_archive(sink.path, "wrist").schema.view == "wrist"


MULTI_RATE = {
    "version": 2,
    "state": [
        {"group": "arm", "rate": 30, "fields": [{"name": "shoulder", "dtype": "f32"}]},
        {"group": "base", "rate": 10, "fields": [{"name": "vx", "dtype": "f32"}]},
    ],
    "action": [{"name": "a", "dtype": "f32"}],
    "videos": [],
    "views": [
        {"name": "fast", "rate": 30, "include": ["arm", "base"]},
        {"name": "slow", "rate": 10, "include": ["arm", "base"]},
        {"name": "arm_only", "rate": 30, "include": ["arm"]},
    ],
}


def _record_multi_rate(directory) -> str:
    info = _session()
    info = SessionInfo(**{**info.__dict__, "schema": RobotSchema.parse(MULTI_RATE),
                          "raw_schema": json.dumps(MULTI_RATE)})
    sink = RrdSink(directory)
    sink.open(info)
    for tick in range(12):
        sink.write_state(State("arm", {"shoulder": float(tick)}, ts(tick)))
        if tick % 3 == 0:
            sink.write_state(State("base", {"vx": float(tick)}, ts(tick) + 1_000))
        sink.write_action(Action(
            group="default", values={"a": float(tick)}, timestamp_us=ts(tick) + 5_000,
            sender="human", active=True, in_reply_to_ts_us=ts(tick)))
    sink.close()
    return sink.path


def _rows(path, view=None):
    archive = read_archive(path, view)
    (episode,) = archive.episodes(EpisodeRule())
    return archive, list(archive.rows(episode, Selection()))


def test_state_groups_stamped_apart_still_form_rows(tmp_path):
    archive, rows = _rows(_record_multi_rate(tmp_path))
    assert (archive.schema.view, archive.schema.fps) == ("fast", 30)
    assert archive.schema.state == ["shoulder", "vx"]
    assert [(r.state, r.action) for r in rows[:4]] == [
        ({"shoulder": 1.0, "vx": 0.0}, {"a": 1.0}),
        ({"shoulder": 2.0, "vx": 0.0}, {"a": 2.0}),
        ({"shoulder": 3.0, "vx": 0.0}, {"a": 3.0}),
        ({"shoulder": 4.0, "vx": 3.0}, {"a": 4.0}),
    ]
    assert len(rows) == 11


def test_the_view_picks_the_rows(tmp_path):
    path = _record_multi_rate(tmp_path)
    archive, rows = _rows(path, "slow")
    assert archive.schema.fps == 10
    assert [r.state["shoulder"] for r in rows] == [3.0, 6.0, 9.0]
    archive, rows = _rows(path, "arm_only")
    assert archive.schema.state == ["shoulder"]
    assert [r.state for r in rows[:2]] == [{"shoulder": 0.0}, {"shoulder": 1.0}]
    archive, rows = _rows(path, "base")
    assert (archive.schema.view, archive.schema.fps) == ("base", 10)
    assert [(r.state["vx"], r.state["shoulder"]) for r in rows] == [
        (0.0, 0.0), (3.0, 3.0), (6.0, 6.0), (9.0, 9.0)]
    with pytest.raises(ValueError, match="no view, state group or camera named 'nope'"):
        read_archive(path, "nope")


def test_mismatched_archives_are_refused(tmp_path, capsys):
    _record(tmp_path / "a", ticks=4)
    _record(tmp_path / "b", ticks=4, fields=["shoulder", "elbow"])
    with pytest.raises(SystemExit) as exit_:
        main(["convert", str(tmp_path / "a"), str(tmp_path / "b"),
              "--output", "lerobotv3", "--root", str(tmp_path / "out")])
    assert exit_.value.code == 1
    assert "cannot share one dataset" in capsys.readouterr().out
    assert not (tmp_path / "out").exists()


def test_lerobotv3_round_trip(tmp_path):
    pytest.importorskip("lerobot.datasets", reason="needs livekit-portal[lerobot]")
    from lerobot.datasets.lerobot_dataset import LeRobotDataset

    _record(tmp_path / "sessions", keypoints=TAKES, shadow=True)
    root = tmp_path / "dataset"
    with pytest.raises(SystemExit) as exit_:
        main(["convert", str(tmp_path / "sessions"), "--output", "lerobotv3",
              "--repo-id", "local/test", "--root", str(root), "--image-writer-threads", "1"])
    assert exit_.value.code == 0

    dataset = LeRobotDataset("local/test", root=root, video_backend="pyav")
    assert dataset.meta.fps == 30
    assert dataset.meta.total_episodes == 2
    assert dataset.num_frames == 10 + 12
    assert dataset.meta.features["observation.state"]["names"] == FIELDS
    assert [dataset.meta.episodes[i]["tasks"] for i in range(2)] == [["pick"], ["place"]]
    for i in range(dataset.num_frames):
        item = dataset[i]
        state = item["observation.state"].numpy()
        action = item["action"].numpy()
        tick = int(state[0]) // 10
        anchor = tick - tick % 2
        np.testing.assert_array_equal(state, list(_values(tick).values()))
        np.testing.assert_array_equal(action, list(_commands(anchor).values()))
        # Video is lossy; the frame only has to be the right tick's.
        pixel = float(item["observation.images.wrist"].mean()) * 255
        assert abs(pixel - _pixel(anchor)) <= 4
