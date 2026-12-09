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

from livekit.portal import PortalError

from .conftest import FOREVER_MS, group, pump, schema


EVERY = {"rate": 200, "max_age_ms": FOREVER_MS}
ROBOT = schema(
    [
        group("arm", {"j1": "f32", "j2": "f32"}, **EVERY),
        group("gripper", {"closed": "bool", "force": "u8"}, **EVERY),
    ],
    [
        group("arm", {"j1_cmd": "f32", "j2_cmd": "f32"}, **EVERY),
        group("gripper", {"close": "bool"}, **EVERY),
    ],
)

EDGES = {
    "f64": [1.0000000001, -1e300],
    "f32": [0.5, -2.0],
    "i32": [-(2**31), 2**31 - 1],
    "i16": [-(2**15), 2**15 - 1],
    "i8": [-128, 127],
    "u32": [0, 2**32 - 1],
    "u16": [0, 2**16 - 1],
    "u8": [0, 255],
    "bool": [True, False],
}
ALL_DTYPES = schema(
    [group("all", {f"s_{d}": d for d in EDGES}, **EVERY)],
    [group("all", {f"a_{d}": d for d in EDGES}, **EVERY)],
)


def _same(got: dict, sent: dict) -> bool:
    return got == sent and all(type(got[n]) is type(v) for n, v in sent.items())


@pytest.mark.parametrize("edge", [0, 1], ids=["low", "high"])
async def test_every_dtype_roundtrips_as_its_python_type(pair, edge):
    pair.schema = ALL_DTYPES
    await pair.start()
    state = {f"s_{d}": values[edge] for d, values in EDGES.items()}
    action = {f"a_{d}": values[edge] for d, values in EDGES.items()}

    states, actions = [], []
    pair.operator.on_state(states.append)
    pair.robot.on_action(actions.append)
    assert await pump(lambda: pair.robot.send_state(state), lambda: states)
    assert await pump(lambda: pair.operator.send_action(action), lambda: actions)

    assert _same(states[0].values, state), states[0].values
    assert _same(actions[0].values, action), actions[0].values
    assert _same(pair.operator.get_state("all").values, state)
    assert _same(pair.operator.get_observation().state, state)
    assert _same(pair.robot.get_action()["all"].values, action)


async def test_one_send_spans_groups_and_each_arrives_on_its_own(pair):
    pair.schema = ROBOT
    await pair.start()
    states = []
    pair.operator.on_state(states.append)
    sample = {"j1": 0.5, "j2": -0.5, "closed": True, "force": 7}

    assert await pump(
        lambda: pair.robot.send_state(sample),
        lambda: {s.group for s in states} == {"arm", "gripper"},
    )
    by_group = {s.group: s for s in states}
    assert by_group["arm"].values == {"j1": 0.5, "j2": -0.5}
    assert by_group["gripper"].values == {"closed": True, "force": 7}
    assert pair.operator.get_state("gripper").values == {"closed": True, "force": 7}
    assert pair.operator.get_state("nope") is None


async def test_groups_of_one_send_share_its_timestamp(pair):
    pair.schema = ROBOT
    await pair.start()
    states = []
    pair.operator.on_state(states.append)
    stamps = lambda name: {s.timestamp_us for s in states if s.group == name}  # noqa: E731
    sample = {"j1": 0.5, "j2": -0.5, "closed": True, "force": 7}
    assert await pump(
        lambda: pair.robot.send_state(sample), lambda: stamps("arm") & stamps("gripper")
    )


async def test_group_sends_only_that_group(pair):
    pair.schema = ROBOT
    await pair.start()
    states = []
    pair.operator.on_state(states.append)
    assert await pump(
        lambda: pair.robot.send_state({"closed": False, "force": 1}, group="gripper"),
        lambda: states,
    )
    await asyncio.sleep(0.2)
    assert {s.group for s in states} == {"gripper"}
    assert pair.operator.get_state("arm") is None


async def test_an_explicit_timestamp_is_the_samples_timestamp(pair):
    pair.schema = ROBOT
    await pair.start()
    states = []
    pair.operator.on_state(states.append)
    ts = pair.robot.get_time_us() + 1_000_000
    assert await pump(
        lambda: pair.robot.send_state({"j1": 0.0, "j2": 0.0}, timestamp_us=ts), lambda: states
    )
    await asyncio.sleep(0.2)
    assert [s.timestamp_us for s in states] == [ts]


async def test_bad_state_sends_raise_and_send_nothing(pair):
    pair.schema = ROBOT
    await pair.start()
    send = pair.robot.send_state
    with pytest.raises(PortalError.MissingFields, match="group 'arm' is missing fields: j2"):
        send({"j1": 0.5})
    with pytest.raises(PortalError.MissingFields, match="group 'gripper' is missing fields: force"):
        send({"j1": 0.5, "j2": 0.5, "closed": True})
    with pytest.raises(PortalError.UnknownField, match="unknown field: j9"):
        send({"j1": 0.5, "j2": 0.5, "j9": 0.5})
    with pytest.raises(PortalError.UnknownGroup, match="unknown group: leg"):
        send({"j1": 0.5, "j2": 0.5}, group="leg")
    with pytest.raises(PortalError.UnknownField, match="unknown field: closed"):
        send({"j1": 0.5, "j2": 0.5, "closed": True}, group="arm")
    with pytest.raises(PortalError.DtypeMismatch, match="'closed' is declared bool but was sent 1"):
        send({"closed": 1, "force": 7})
    with pytest.raises(PortalError.DtypeMismatch, match="'force' is declared u8 but was sent true"):
        send({"closed": True, "force": True})
    with pytest.raises(PortalError.DtypeMismatch, match="'force' is declared u8 but was sent 2.5"):
        send({"closed": True, "force": 2.5})
    with pytest.raises(PortalError.DtypeMismatch, match="'force' is declared u8 but was sent NaN"):
        send({"closed": True, "force": float("nan")})
    assert pair.robot.get_metrics().transport.states_sent == 0


async def test_bad_action_sends_raise_on_the_operator(pair):
    pair.schema = ROBOT
    await pair.start()
    send = pair.operator.send_action
    with pytest.raises(PortalError.MissingFields, match="group 'arm' is missing fields: j2_cmd"):
        send({"j1_cmd": 0.5})
    with pytest.raises(PortalError.UnknownField, match="unknown field: j1"):
        send({"j1": 0.5})
    with pytest.raises(PortalError.UnknownGroup):
        send({"close": True}, group="leg")
    with pytest.raises(PortalError.DtypeMismatch, match="'close' is declared bool"):
        send({"close": 1.0})
    with pytest.raises(PortalError.DtypeMismatch, match="'j1_cmd' is declared f32 but was sent true"):
        send({"j1_cmd": True, "j2_cmd": 0.0})
    assert pair.operator.get_metrics().transport.actions_sent == 0


async def test_actions_span_groups_and_the_robot_reads_them_by_group(pair):
    pair.schema = ROBOT
    await pair.start()
    heard = []
    pair.robot.on_action(heard.append)
    command = {"j1_cmd": 1.0, "j2_cmd": 2.0, "close": True}

    assert await pump(
        lambda: pair.operator.send_action(command),
        lambda: set(pair.robot.get_action()) == {"arm", "gripper"},
    )
    actions = pair.robot.get_action()
    assert actions["arm"].values == {"j1_cmd": 1.0, "j2_cmd": 2.0}
    assert actions["gripper"].values == {"close": True}
    for name, action in actions.items():
        assert (action.group, action.sender, action.active) == (name, "operator", True)
        assert action.in_reply_to_ts_us is None
    assert {a.group for a in heard} == {"arm", "gripper"}

    await asyncio.sleep(0.3)
    before = pair.robot.get_action()["arm"].timestamp_us
    assert await pump(
        lambda: pair.operator.send_action({"close": False}, group="gripper"),
        lambda: pair.robot.get_action()["gripper"].values == {"close": False},
    )
    assert pair.robot.get_action()["arm"].timestamp_us == before


async def test_counters_follow_what_was_sent_and_received(pair):
    pair.schema = ROBOT
    await pair.start()
    sample = {"j1": 0.5, "j2": -0.5, "closed": True, "force": 7}
    assert await pump(
        lambda: pair.robot.send_state(sample),
        lambda: pair.operator.get_metrics().transport.states_received >= 4,
    )
    sent = pair.robot.get_metrics().transport.states_sent
    assert 4 <= pair.operator.get_metrics().transport.states_received <= sent
    assert sent % 2 == 0

    pair.operator.reset_metrics()
    assert pair.operator.get_metrics().transport.states_received == 0


async def test_values_come_back_in_schema_order(pair):
    names = ["zeta", "alpha", "mid", "beta", "omega", "kappa"]
    pair.schema = schema(
        [group("s", {n: "f32" for n in names}, **EVERY)],
        [group("a", {f"{n}_cmd": "f32" for n in names}, **EVERY)],
        telemetry=[{"name": f"{n}_t", "dtype": "f32"} for n in names],
    )
    pair.operator_kwargs = {"action_subscription": "all"}
    await pair.start()
    shuffled = sorted(names)
    telemetry = []
    pair.operator.on_telemetry(telemetry.append)

    def robot_side():
        pair.robot.send_state({n: 1.0 for n in shuffled})
        pair.robot.send_telemetry({f"{n}_t": 1.0 for n in shuffled})

    assert await pump(robot_side, lambda: pair.operator.get_observation() and telemetry)
    assert await pump(
        lambda: pair.operator.send_action({f"{n}_cmd": 1.0 for n in shuffled}), pair.robot.get_action
    )
    obs = pair.operator.get_observation()
    assert list(obs.groups["s"].values) == names
    assert list(obs.state) == names
    assert list(pair.operator.get_state("s").values) == names
    assert list(telemetry[0].values) == [f"{n}_t" for n in names]
    assert list(pair.robot.get_action()["a"].values) == [f"{n}_cmd" for n in names]
    assert list(pair.operator.get_action("a").values) == [f"{n}_cmd" for n in names]
