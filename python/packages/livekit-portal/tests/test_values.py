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
import gc
import json
import weakref
from types import SimpleNamespace

import numpy as np
import pytest

from livekit.portal import (
    GroupSample,
    Observation,
    Observer,
    Operator,
    PortalError,
    Robot,
    Role,
    RpcError,
    Source,
    VideoFrameData,
    frame_bytes_to_numpy_rgb,
)
from livekit.portal import livekit_portal_ffi as ffi
from livekit.portal import (
    _Dispatcher,
    _from_ffi,
    _to_ffi,
    _wrap_action,
    _wrap_observation,
    _wrap_state,
    _wrap_telemetry,
)

SCHEMA = {
    "version": 2,
    "state": [{"name": "s_f32", "dtype": "f32"}, {"name": "s_u8", "dtype": "u8"}, {"name": "s_bool", "dtype": "bool"}],
    "action": [{"name": "a_f32", "dtype": "f32"}, {"name": "a_bool", "dtype": "bool"}],
    "telemetry": [{"name": "battery", "dtype": "f32"}, {"name": "charging", "dtype": "bool"}],
}


def _fields(**values) -> list:
    """As Rust hands them over: typed, in schema order."""
    def value(v):
        if isinstance(v, bool):
            return ffi.Value.BOOL(v)
        return ffi.Value.INT(v) if isinstance(v, int) else ffi.Value.FLOAT(v)
    return [ffi.FieldValue(name=n, value=value(v)) for n, v in values.items()]


def test_python_and_numpy_scalars_keep_their_kind():
    sent = _to_ffi(
        {"f": 1.5, "i": 3, "b": True, "nb": np.bool_(False), "ni": np.uint8(7), "nf": np.float32(0.5), "big": 2**70}
    )
    assert sent == {
        "f": ffi.Value.FLOAT(1.5),
        "i": ffi.Value.INT(3),
        "b": ffi.Value.BOOL(True),
        "nb": ffi.Value.BOOL(False),
        "ni": ffi.Value.INT(7),
        "nf": ffi.Value.FLOAT(0.5),
        "big": ffi.Value.FLOAT(float(2**70)),
    }


def test_received_values_keep_their_type_and_schema_order():
    values = _from_ffi(_fields(z=0.5, a=3, m=True))
    assert list(values) == ["z", "a", "m"]
    assert [type(v) for v in values.values()] == [float, int, bool]


def test_every_record_is_unwrapped():
    state = _wrap_state(ffi.State(group="default", values=_fields(s_f32=0.5, s_u8=1, s_bool=True), timestamp_us=5))
    assert (state.group, state.timestamp_us, state.values) == ("default", 5, {"s_f32": 0.5, "s_u8": 1, "s_bool": True})

    action = _wrap_action(
        ffi.Action(
            group="default", values=_fields(a_f32=1.0, a_bool=False), timestamp_us=7, in_reply_to_ts_us=5,
            sender="op", active=False,
        )
    )
    assert action.values == {"a_f32": 1.0, "a_bool": False}
    assert (action.timestamp_us, action.in_reply_to_ts_us, action.sender, action.active) == (7, 5, "op", False)

    telemetry = _wrap_telemetry(
        ffi.Telemetry(values=_fields(battery=0.5, charging=False), timestamp_us=9, sender="robot")
    )
    assert telemetry.values == {"battery": 0.5, "charging": False}


def test_observations_flatten_to_one_state():
    sample = ffi.GroupSample(values=_fields(s_bool=True, s_u8=4), timestamp_us=4, source=Source.HELD)
    obs = _wrap_observation(
        ffi.Observation(view="policy", timestamp_us=5, groups={"default": sample}, frames={})
    )
    group = obs.groups["default"]
    assert (obs.view, obs.timestamp_us, group.timestamp_us, group.source) == ("policy", 5, 4, Source.HELD)
    assert obs.state == group.values == {"s_bool": True, "s_u8": 4}


def test_state_merges_every_group():
    obs = Observation(
        view="v",
        timestamp_us=3,
        groups={
            "arm": GroupSample({"j1": 0.5}, 3, Source.LIVE),
            "base": GroupSample({"vx": 1.0, "wz": 2.0}, 1, Source.LIVE),
        },
        frames={},
    )
    assert obs.state == {"j1": 0.5, "vx": 1.0, "wz": 2.0}


def test_frames_are_checked_before_they_are_sent():
    robot = Robot({**SCHEMA, "videos": [{"name": "cam", "codec": "vp8"}]})
    with pytest.raises(ValueError, match="uint8 with shape"):
        robot.send_video_frame("cam", np.zeros((4, 4), dtype=np.uint8))
    with pytest.raises(ValueError, match="width and height are required"):
        robot.send_video_frame("cam", b"\x00" * 48)
    with pytest.raises(ValueError, match="size mismatch"):
        robot.send_video_frame("cam", b"\x00" * 47, width=4, height=4)
    with pytest.raises(PortalError.UnknownVideo):
        robot.send_video_frame("nope", np.zeros((4, 4, 3), dtype=np.uint8))


def test_a_frame_is_handed_over_as_rgb_bytes():
    robot = Robot({**SCHEMA, "videos": [{"name": "cam", "codec": "vp8"}]})
    sent = []
    robot._inner = SimpleNamespace(
        send_video_frame=lambda f, rgb: sent.append((f.video, rgb, f.width, f.height, f.timestamp_us))
    )
    pixels = np.arange(2 * 4 * 3, dtype=np.uint8).reshape(2, 4, 3)
    whole = bytearray(pixels.tobytes())
    robot.send_video_frame("cam", pixels, timestamp_us=5)
    robot.send_video_frame("cam", whole, width=4, height=2)
    robot.send_video_frame("cam", np.frombuffer(whole, dtype=np.uint8).reshape(2, 4, 3))
    robot.send_video_frame("cam", np.frombuffer(whole, dtype=np.uint8).reshape(2, 4, 3)[:, ::-1])
    assert [s[1:] for s in sent] == [
        (pixels.tobytes(), 4, 2, 5),
        (whole, 4, 2, None),
        (whole, 4, 2, None),
        (pixels[:, ::-1].tobytes(), 4, 2, None),
    ]
    # Handed over in place: no copy of what Portal can read as it is.
    assert sent[1][1] is whole and sent[2][1] is whole


def test_a_received_frame_is_converted_once_when_its_data_is_first_read():
    reads = []

    def read_rgb(out: bytearray) -> None:
        reads.append(len(out))
        out[:] = bytes(range(len(out)))

    handle = SimpleNamespace(
        width=lambda: 2, height=lambda: 1, timestamp_us=lambda: 7, source=lambda: Source.LIVE, read_rgb=read_rgb
    )
    frame = VideoFrameData._wrap(handle)
    assert (frame.width, frame.height, frame.timestamp_us, reads) == (2, 1, 7, [])
    assert frame.data == bytearray(range(6)) and frame.data is frame.data
    assert reads == [6]


def test_reading_a_frame_leaves_no_ctypes_cycle_pinning_its_buffer():
    import ctypes

    size = 3 * 64 * 64
    # As the generated FFI lends the bytearray to Rust.
    read_rgb = lambda out: ffi._UniffiFfiConverterByMutRefBytes.lower(out)  # noqa: E731
    handle = SimpleNamespace(
        width=lambda: 64, height=lambda: 64, timestamp_us=lambda: 0, source=lambda: Source.LIVE, read_rgb=read_rgb
    )
    VideoFrameData._wrap(handle).data
    pinned = [o for o in gc.get_objects() if isinstance(o, ctypes.Array) and len(o) == size]
    assert pinned == []


def test_frame_bytes_read_as_rows_of_rgb_pixels():
    data = bytes(range(2 * 4 * 3))
    pixels = frame_bytes_to_numpy_rgb(data, 4, 2)
    assert pixels.shape == (2, 4, 3) and pixels[1, 0].tolist() == [12, 13, 14]
    with pytest.raises(ValueError, match="expected 24 bytes"):
        frame_bytes_to_numpy_rgb(data[:-1], 4, 2)


def test_an_observation_reaches_its_views_callback_and_the_one_for_every_view():
    op = Operator()
    by_view, every = [], []
    op.on_observation(lambda o: by_view.append(o.view), view="fast")
    op.on_observation(lambda o: every.append(o.view))
    for view in ("fast", "slow"):
        op._dispatcher.on_observation(ffi.Observation(view=view, timestamp_us=1, groups={}, frames={}))
    assert (by_view, every) == (["fast"], ["fast", "slow"])


def _robot_participant(peer):
    """What `find_robot_participant` gives `peer`."""
    text = json.dumps(SCHEMA)
    info = ffi.RobotParticipantInfo(identity="robot", yaml=text, schema_json=ffi.schema_to_json(text), rpc_tools_json="[]")
    return peer._set_robot(info)


def test_a_robot_change_hands_over_the_participant_get_robot_participant_returns():
    op = Operator()
    changes = []
    op.on_robot_changed(changes.append)
    text = json.dumps(SCHEMA)
    op._dispatcher.on_robot_changed(
        ffi.RobotParticipantInfo(
            identity="robot", yaml=text, schema_json=ffi.schema_to_json(text), rpc_tools_json="[]"
        )
    )
    op._dispatcher.on_robot_changed(None)
    robot, gone = changes
    assert robot.identity == "robot" and list(robot.get_schema().state) == ["default"]
    assert (repr(robot), robot.role) == ("RobotParticipant('robot')", Role.ROBOT)
    assert gone is None and op.get_robot_participant() is None


def test_each_role_has_only_its_own_methods():
    robot, operator, observer = Robot(SCHEMA), Operator(), Observer()
    for name in ("send_state", "send_video_frame"):
        assert hasattr(robot, name) and not hasattr(operator, name) and not hasattr(observer, name)
    for name in ("get_observation", "add_view", "find_robot_participant", "on_state"):
        assert not hasattr(robot, name) and hasattr(operator, name) and hasattr(observer, name)
    assert hasattr(operator, "send_action")
    assert not hasattr(robot, "send_action") and not hasattr(observer, "send_action")
    assert hasattr(observer, "record_to") and not hasattr(operator, "record_to")
    assert [p.role.name for p in (robot, operator, observer)] == ["ROBOT", "OPERATOR", "OBSERVER"]


def test_the_core_refuses_what_the_wrapper_hides():
    with pytest.raises(PortalError.WrongRole):
        Observer()._inner.send_action(ffi.SendAction(values={"a": ffi.Value.FLOAT(1.0)}))
    with pytest.raises(PortalError.WrongRole):
        Operator()._inner.send_state(ffi.SendState(values={"j": ffi.Value.FLOAT(1.0)}))
    with pytest.raises(PortalError.WrongRole):
        Robot(SCHEMA)._inner.add_view(ffi.View(name="v", rate=1.0, include=["default"], tick=None))


def test_a_peer_that_never_connected_answers_with_nothing():
    op = Operator(action_subscription="all")
    assert op.get_observation() is None and op.get_state("arm") is None and op.get_video_frame("cam") is None
    assert op.get_actions() == {} and op.get_action("arm") is None
    assert op.get_telemetry("robot") is None
    robot = Robot(SCHEMA)
    assert robot.get_actions() == {} and robot.get_action("default") is None
    with pytest.raises(PortalError.NotConnected):
        op.send_telemetry({"battery": 1.0})


def _fake_inner(**methods) -> SimpleNamespace:
    def async_returning(value):
        async def call(*args):
            calls.append(args)
            if isinstance(value, BaseException):
                raise value
            return value
        return call

    calls: list = []
    inner = SimpleNamespace(**{name: async_returning(value) for name, value in methods.items()})
    inner.calls = calls
    return inner


async def test_timeouts_are_seconds():
    op = Operator()
    info = _robot_participant(Operator())._info
    participant = ffi.ParticipantInfo(identity="x", role=Role.OPERATOR, yaml="", schema_json="{}", rpc_tools_json="[]")
    op._inner = _fake_inner(perform_rpc="", find_robot_participant=info, find_participant=participant)
    await op.perform_rpc("go", timeout=1.5)
    await op.perform_rpc("go")
    await op.find_robot_participant(timeout=0.25)
    await op.find_participant("x", timeout=2)
    (first,), (second,), (robot_ms,), (_, participant_ms) = op._inner.calls
    assert (first.timeout_ms, second.timeout_ms, robot_ms, participant_ms) == (1500, None, 250, 2000)


async def test_an_error_a_call_is_answered_with_raises_rpc_error():
    answered = ffi.PortalError.Rpc(code=4001, message="no", data="why")
    op = Operator()
    op._inner = _fake_inner(perform_rpc=answered, set_active_operator=answered, call_peer=answered)
    robot = _robot_participant(op)
    for call in (op.perform_rpc("go"), op.set_active_operator("x"), robot.call("go", x=1)):
        with pytest.raises(RpcError) as raised:
            await call
        assert (raised.value.code, raised.value.message, raised.value.data) == (4001, "no", "why")
    (call_peer,) = op._inner.calls[-1]
    assert (call_peer.identity, call_peer.method, json.loads(call_peer.arguments_json)) == ("robot", "go", {"x": 1})


async def test_an_async_callback_is_kept_until_done_and_its_error_reported(capsys):
    dispatcher = _Dispatcher()
    dispatcher.loop = asyncio.get_running_loop()
    done = asyncio.Event()

    async def fails(_telemetry) -> None:
        await asyncio.sleep(0)
        done.set()
        raise ValueError("boom")

    dispatcher.callbacks["telemetry"] = fails
    dispatcher.on_telemetry(ffi.Telemetry(values=[], timestamp_us=1, sender="robot"))
    await asyncio.sleep(0)
    assert len(dispatcher.tasks) == 1
    await done.wait()
    await asyncio.sleep(0)
    assert dispatcher.tasks == set()
    assert "ValueError: boom" in capsys.readouterr().err


def test_recording_needs_the_robot_first():
    observer = Observer()
    assert observer.get_metrics().observer.recording is False
    observer.stop_recording()
    with pytest.raises(RuntimeError, match="find_robot_participant"):
        observer.record_to(object())  # type: ignore[arg-type]


class _NullSink:
    def __getattr__(self, name):
        return lambda *args: None


async def test_a_connection_the_server_ends_finishes_the_recording():
    observer = Observer()
    _robot_participant(observer)
    inner = observer._inner
    observer._inner = SimpleNamespace(
        set_raw_state=lambda _: None, watch_video=lambda _: None, unwatch_video=lambda _: None, room_name=lambda: "lab", identity=lambda: "rec",
        get_time_us=inner.get_time_us, get_metrics=inner.get_metrics,
    )
    observer._dispatcher.loop = asyncio.get_running_loop()
    reasons = []
    observer.on_disconnected(reasons.append)
    observer.record_to(_NullSink(), metrics_interval_s=None)
    observer._dispatcher.on_disconnected("PARTICIPANT_REMOVED")
    await asyncio.sleep(0)
    await asyncio.gather(*observer._dispatcher.tasks)
    assert reasons == ["PARTICIPANT_REMOVED"]
    assert observer.get_metrics().observer.recording is False


def test_stopping_a_recording_puts_back_what_the_user_chose():
    schema = {**SCHEMA, "videos": [{"name": "front", "codec": "h264"}, {"name": "wrist", "codec": "h264"}]}
    text = json.dumps(schema)
    for chosen in (False, True):
        observer = Observer()
        observer.set_raw_state(chosen)
        observer._set_robot(
            ffi.RobotParticipantInfo(identity="robot", yaml=text, schema_json=ffi.schema_to_json(text), rpc_tools_json="[]")
        )
        raw_state, watched = [], set()
        inner = observer._inner
        observer._inner = SimpleNamespace(
            set_raw_state=raw_state.append, watch_video=watched.add, unwatch_video=watched.discard,
            room_name=lambda: "lab", identity=lambda: "rec",
            get_time_us=inner.get_time_us, get_metrics=inner.get_metrics,
        )
        observer.on_video_frame("wrist", lambda video, frame: None)
        observer.record_to(_NullSink(), metrics_interval_s=None)
        assert watched == {"front", "wrist"}
        observer.stop_recording()
        assert raw_state == [True, chosen]
        assert watched == {"wrist"}


async def test_invalid_keypoint_arguments_fail_before_sending():
    op = Operator()
    with pytest.raises(TypeError, match="must be str"):
        await op.send_keypoint(1)  # type: ignore[arg-type]
    with pytest.raises(TypeError, match="payload must be a dict"):
        await op.send_keypoint("idle", ["not", "a", "dict"])  # type: ignore[arg-type]


def test_a_dropped_peer_is_freed():
    peer = Operator()
    peer.on_participants_changed(lambda participants: None)
    alive = weakref.ref(peer)
    del peer
    gc.collect()
    assert alive() is None
