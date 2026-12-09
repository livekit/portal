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

import gc
import time
import weakref

import numpy as np
import pytest

from livekit.portal import (
    GroupSample,
    Observation,
    Observer,
    Operator,
    PortalError,
    Robot,
    RobotSchema,
    Source,
)
from livekit.portal import livekit_portal_ffi as ffi
from livekit.portal import _from_ffi, _to_ffi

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
    d = Robot(SCHEMA)._dispatcher
    state = d.wrap_state(ffi.State(group="default", values=_fields(s_f32=0.5, s_u8=1, s_bool=True), timestamp_us=5))
    assert (state.group, state.timestamp_us, state.values) == ("default", 5, {"s_f32": 0.5, "s_u8": 1, "s_bool": True})

    action = d.wrap_action(
        ffi.Action(
            group="default", values=_fields(a_f32=1.0, a_bool=False), timestamp_us=7, in_reply_to_ts_us=5,
            sender="op", active=False,
        )
    )
    assert action.values == {"a_f32": 1.0, "a_bool": False}
    assert (action.timestamp_us, action.in_reply_to_ts_us, action.sender, action.active) == (7, 5, "op", False)

    telemetry = d.wrap_telemetry(
        ffi.Telemetry(values=_fields(battery=0.5, charging=False), timestamp_us=9, sender="robot")
    )
    assert telemetry.values == {"battery": 0.5, "charging": False}


def test_observations_flatten_to_one_state():
    d = Robot(SCHEMA)._dispatcher
    sample = ffi.GroupSample(values=_fields(s_bool=True, s_u8=4), timestamp_us=4, source=Source.HELD)
    obs = d.wrap_observation(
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
    with pytest.raises(PortalError.UnknownVideoTrack):
        robot.send_video_frame("nope", np.zeros((4, 4, 3), dtype=np.uint8))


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
        Observer()._inner.send_action({"a": ffi.Value.FLOAT(1.0)}, None, None, None)
    with pytest.raises(PortalError.WrongRole):
        Operator()._inner.send_state({"j": ffi.Value.FLOAT(1.0)}, None, None)
    with pytest.raises(PortalError.WrongRole):
        Robot(SCHEMA)._inner.add_view(ffi.View(name="v", rate=1.0, include=["default"], tick=None))


def test_a_peer_that_never_connected_answers_with_nothing():
    op = Operator(action_subscription="all")
    assert op.get_observation() is None and op.get_observation("policy") is None
    assert op.get_state("arm") is None and op.get_video_frame("cam") is None
    assert op.get_actions() == {} and op.get_action("arm") is None
    assert op.get_telemetry("robot") is None
    assert (op.identity, op.get_active_operator()) == (None, None)
    assert op.get_participants() == []
    assert not op.is_time_synced()
    assert abs(op.get_time_us() - time.time() * 1e6) < 1e6, "local time until the first sync"
    m = op.get_metrics()
    assert (m.transport.states_received, m.sync.observations_emitted) == (0, 0)
    assert Robot(SCHEMA).get_action() == {}


@pytest.mark.parametrize("role", [Operator, Observer])
def test_an_operators_get_action_needs_a_group(role):
    with pytest.raises(TypeError):
        role().get_action()  # type: ignore[call-arg]


REMOVED = [
    "get_operator_participants", "get_observer_participants", "find_operator_participant",
    "find_observer_participant", "on_operator_joined", "on_operator_left", "on_observation_dropped",
    "reset_metrics", "on_time_synced", "wait_time_synced",
]


@pytest.mark.parametrize("role", [Operator, Observer])
def test_removed_methods_are_gone(role):
    peer = role()
    assert [name for name in REMOVED if hasattr(peer, name)] == []
    assert not hasattr(Robot(SCHEMA), "on_operator_joined")


def test_sending_before_the_robot_is_known_fails():
    op = Operator()
    with pytest.raises(PortalError.NoRobot):
        op.send_action({"a": 1.0})
    with pytest.raises(PortalError.NotConnected):
        op.send_telemetry({"battery": 1.0})
    with pytest.raises(PortalError.UnknownView):
        op.remove_view("nope")


def test_recording_needs_the_robot_first():
    observer = Observer()
    assert observer.get_metrics().observer.recording is False
    observer.stop_recording()
    with pytest.raises(RuntimeError, match="find_robot_participant"):
        observer.record_to(object())  # type: ignore[arg-type]


async def test_invalid_keypoint_arguments_fail_before_sending():
    op = Operator()
    with pytest.raises(TypeError, match="type must be a str"):
        await op.send_keypoint(1)  # type: ignore[arg-type]
    with pytest.raises(TypeError, match="payload must be a dict"):
        await op.send_keypoint("idle", ["not", "a", "dict"])  # type: ignore[arg-type]


@pytest.mark.parametrize("role", [Operator, Observer])
def test_a_dropped_peer_is_freed(role):
    peer = role()
    peer.on_participants_changed(lambda participants: None)
    alive = weakref.ref(peer)
    del peer
    gc.collect()
    assert alive() is None
