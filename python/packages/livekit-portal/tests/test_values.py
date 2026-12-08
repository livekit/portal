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
from livekit.portal._schema import Casts, cast, check

DTYPES = {
    "f64": float, "f32": float,
    "i32": int, "i16": int, "i8": int, "u32": int, "u16": int, "u8": int,
    "bool": bool,
}
FIELDS = [{"name": f"s_{d}", "dtype": d} for d in DTYPES]
SCHEMA = {
    "version": 2,
    "role": "robot",
    "state": FIELDS,
    "action": [{"name": f"a_{d}", "dtype": d} for d in DTYPES],
    "telemetry": [{"name": "battery", "dtype": "f32"}, {"name": "charging", "dtype": "bool"}],
}
CASTS = Casts(RobotSchema.parse(SCHEMA))


def _raw(prefix: str) -> dict:
    return {f"{prefix}_{d}": 1.0 for d in DTYPES}


def test_received_values_get_the_python_type_of_their_dtype():
    values = cast(_raw("s"), CASTS.state)
    assert {n: type(v) for n, v in values.items()} == {f"s_{d}": t for d, t in DTYPES.items()}
    assert values["s_bool"] is True and values["s_u8"] == 1


def test_every_record_is_typed():
    d = Robot(SCHEMA)._dispatcher
    state = d.wrap_state(ffi.State(group="default", values=_raw("s"), timestamp_us=5))
    assert (state.group, state.timestamp_us) == ("default", 5)
    assert type(state.values["s_i16"]) is int and state.values["s_bool"] is True

    action = d.wrap_action(
        ffi.Action(
            group="default", values=_raw("a"), timestamp_us=7, in_reply_to_ts_us=5,
            sender="op", active=False,
        )
    )
    assert type(action.values["a_u32"]) is int and type(action.values["a_f32"]) is float
    assert (action.timestamp_us, action.in_reply_to_ts_us, action.sender, action.active) == (7, 5, "op", False)

    telemetry = d.wrap_telemetry(
        ffi.Telemetry(values={"battery": 0.5, "charging": 0.0}, timestamp_us=9, sender="robot")
    )
    assert telemetry.values == {"battery": 0.5, "charging": False}
    assert telemetry.values["charging"] is False


def test_observations_are_typed_and_flatten_to_one_state():
    d = Robot(SCHEMA)._dispatcher
    sample = ffi.GroupSample(values=_raw("s"), timestamp_us=4, source=Source.HELD)
    obs = d.wrap_observation(
        ffi.Observation(view="policy", timestamp_us=5, groups={"default": sample}, frames={})
    )
    group = obs.groups["default"]
    assert (obs.view, obs.timestamp_us, group.timestamp_us, group.source) == ("policy", 5, 4, Source.HELD)
    assert group.values["s_bool"] is True and type(group.values["s_i8"]) is int
    assert obs.state == group.values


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


def test_a_peer_without_a_schema_passes_values_through_as_floats():
    assert cast({"x": 1.0}, Casts().state) == {"x": 1.0}


def test_python_and_numpy_scalars_are_accepted():
    sent = check(
        {"s_f32": 1, "s_i16": np.int16(-3), "s_u8": np.uint8(7), "s_f64": np.float32(0.5),
         "s_bool": np.bool_(True)},
        CASTS.state,
    )
    assert sent == {"s_f32": 1.0, "s_i16": -3.0, "s_u8": 7.0, "s_f64": 0.5, "s_bool": 1.0}
    assert all(type(v) is float for v in sent.values())


@pytest.mark.parametrize(
    "values, declared",
    [
        ({"s_f32": True}, "numeric"),
        ({"s_u8": False}, "numeric"),
        ({"s_i32": np.bool_(True)}, "numeric"),
        ({"s_bool": 1}, "bool"),
        ({"s_bool": 0.0}, "bool"),
    ],
    ids=str,
)
def test_a_bool_and_a_number_are_never_mixed_up(values, declared):
    (name,) = values
    with pytest.raises(PortalError.DtypeMismatch, match=f"'{name}' is declared {declared}"):
        check(values, CASTS.state)


def test_a_fraction_is_not_sent_to_an_integer_field():
    assert check({"s_u8": 2.0, "s_i16": np.float32(-3.0)}, CASTS.state) == {"s_u8": 2.0, "s_i16": -3.0}
    with pytest.raises(PortalError.DtypeMismatch, match="'s_u8' is declared an integer"):
        check({"s_u8": 2.5}, CASTS.state)
    with pytest.raises(PortalError.DtypeMismatch, match="'s_i16' is declared an integer"):
        check({"s_i16": float("nan")}, CASTS.state)


def test_each_send_checks_against_its_own_section():
    robot = Robot(SCHEMA)
    with pytest.raises(PortalError.DtypeMismatch, match="s_f32"):
        robot.send_state({"s_f32": True})
    with pytest.raises(PortalError.DtypeMismatch, match="charging"):
        robot.send_telemetry({"charging": 1.0})
    with pytest.raises(PortalError.NotConnected):
        robot.send_state({f"s_{d}": t(1) for d, t in DTYPES.items()})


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
        Observer()._inner.send_action({"a": 1.0}, None, None, None)
    with pytest.raises(PortalError.WrongRole):
        Operator()._inner.send_state({"j": 1.0}, None, None)
    with pytest.raises(PortalError.WrongRole):
        Robot(SCHEMA)._inner.add_view(ffi.View(name="v", rate=1.0, include=["default"], tick=None))


def test_a_peer_that_never_connected_answers_with_nothing():
    op = Operator(action_subscription="all")
    assert op.get_observation() is None and op.get_observation("policy") is None
    assert op.get_state("arm") is None and op.get_video_frame("cam") is None
    assert op.get_action() == {} and op.get_action("arm") is None
    assert op.get_telemetry("robot") is None
    assert (op.identity, op.get_active_operator()) == (None, None)
    assert op.get_operator_participants() == [] and op.get_observer_participants() == []
    assert not op.is_time_synced()
    assert abs(op.get_time_us() - time.time() * 1e6) < 1e6, "local time until the first sync"
    m = op.get_metrics()
    assert (m.transport.states_received, m.sync.observations_emitted) == (0, 0)
    assert Robot(SCHEMA).get_action() == {}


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
    alive = weakref.ref(peer)
    del peer
    gc.collect()
    assert alive() is None
