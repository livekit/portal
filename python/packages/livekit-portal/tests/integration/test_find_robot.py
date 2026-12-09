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

import sys
import types

import pytest

from livekit.portal import Observer, Operator, PortalError, Source, View
from livekit.portal import livekit_portal_ffi as ffi

from .conftest import FOREVER_MS, group, pump, schema, wait_for


YAML = """
version: 2
role: robot
meta: { description: "Test arm" }
state:
  - group: arm
    rate: 50
    fields:
      - { name: j1, dtype: f32, meta: { unit: rad } }   # shoulder
      - { name: grip, dtype: bool }
  - group: base
    rate: 10
    fields: [{ name: vx, dtype: f64 }]
action:
  - group: arm
    rate: 50
    fields: [{ name: j1_cmd, dtype: f32 }]
telemetry:
  - { name: battery, dtype: f32 }
views:
  - { name: policy, rate: 10, include: [arm, base] }
"""


def _declare(robot) -> None:
    @robot.rpc
    def home(speed: float = 1.0) -> str:
        """Go home."""
        return f"home:{speed}"

    @robot.rpc
    def calibrate() -> None:
        pass


async def test_the_schema_is_fetched_from_the_room(pair):
    pair.schema = YAML
    pair.declare = _declare
    await pair.start()
    found = pair.found

    assert found.identity == "robot"
    raw = found.get_raw_schema()
    assert raw == pair.robot.get_raw_schema() and raw.startswith(YAML), "comments and all"
    assert found.get_schema() == pair.robot.get_schema()
    assert found.get_schema().state["arm"].fields["j1"].meta == {"unit": "rad"}
    assert list(found.get_schema().rpcs) == ["home", "calibrate"]
    assert found.schema_name == ffi.schema_name(raw)
    assert pair.operator.get_robot_participant() is found
    assert pair.operator.get_views() == [View("policy", 10.0, ["arm", "base"])]
    assert pair.operator.is_time_synced()


async def test_declared_rpcs_become_tools(pair, monkeypatch):
    pair.schema = YAML
    pair.declare = _declare
    await pair.start()
    # A stand-in for `livekit.agents.function_tool`, which is not installed.
    agents = types.ModuleType("livekit.agents")
    agents.function_tool = lambda f, raw_schema: (raw_schema, f)
    monkeypatch.setitem(sys.modules, "livekit.agents", agents)
    (spec, call), _ = pair.found.get_rpc_tools()
    assert spec["name"] == "home"
    assert await call({"speed": 2}) == '"home:2.0"'


@pytest.mark.parametrize(
    "role, old, new, difference",
    [
        (Operator, "{ name: grip, dtype: bool }", "{ name: grip, dtype: u8 }", "state group 'arm': fields differ"),
        (Observer, "base", "wheels", "state group 'base'"),
    ],
    ids=["operator-dtype", "observer-group-name"],
)
async def test_a_robot_with_another_schema_is_rejected(pair, role, old, new, difference):
    assert old in YAML
    pair.schema = YAML
    await pair.start_robot()
    peer = await pair.add(role(robot_schema=YAML.replace(old, new)), "peer", find=False)
    with pytest.raises(PortalError.RobotRejected, match=difference):
        await peer.find_robot_participant()
    assert peer.get_robot_participant() is None


OFF_THE_WIRE = [
    ("# shoulder", "# the shoulder joint"),
    ("rate: 50", "rate: 25"),
    ("meta: { unit: rad }", "meta: { unit: deg }"),
    ("  - { name: policy, rate: 10, include: [arm, base] }", "  - { name: mine, rate: 1, include: [arm] }"),
]


async def test_differences_off_the_wire_are_accepted(pair):
    expected = YAML
    for old, new in OFF_THE_WIRE:
        assert old in expected
        expected = expected.replace(old, new)
    pair.schema = YAML
    await pair.start_robot()
    op = await pair.add(Operator(robot_schema=expected), "operator", find=False)
    found = await op.find_robot_participant()
    assert found.get_raw_schema() == YAML


OLD = schema([group("arm", {"j": "f32"}, rate=100, max_age_ms=FOREVER_MS)])
NEW = schema(
    [group("arm", {"j": "f32", "grip": "bool"}, rate=100, max_age_ms=FOREVER_MS)],
    [group("arm", {"cmd": "i16"}, rate=100, max_age_ms=FOREVER_MS)],
)


async def test_a_robot_that_leaves_is_seen_leaving(pair):
    await pair.start()
    changes = []
    pair.operator.on_robot_changed(changes.append)
    await pair.robot.disconnect()
    assert await wait_for(lambda: changes == [None])
    assert pair.operator.get_robot_participant() is None
    with pytest.raises(PortalError.NoRobot):
        pair.operator.send_action({"a": 1.0})
    with pytest.raises(PortalError.NoRobot):
        await pair.operator.set_active_operator("operator")


async def test_a_robot_back_with_another_schema_replaces_the_old_one(pair):
    pair.schema = OLD
    await pair.start()
    old = pair.found
    changes = []
    pair.operator.on_robot_changed(changes.append)
    assert await pump(
        lambda: pair.robot.send_state({"j": 1.0}), lambda: pair.operator.get_observation()
    )
    assert pair.operator.get_observation().state == {"j": 1.0}

    await pair.start_robot(NEW)
    assert await wait_for(lambda: len(changes) == 2)
    gone, new = changes
    assert gone is None
    assert new is pair.operator.get_robot_participant() and new.schema_name != old.schema_name
    assert list(new.get_schema().state["arm"].fields) == ["j", "grip"]
    assert list(old.get_schema().state["arm"].fields) == ["j"]

    def typed():
        obs = pair.operator.get_observation()
        return obs is not None and "grip" in obs.state

    assert await pump(lambda: pair.robot.send_state({"j": 2.0, "grip": True}), typed)
    obs = pair.operator.get_observation()
    assert obs.state == {"j": 2.0, "grip": True} and obs.groups["arm"].source == Source.LIVE
    assert obs.state["grip"] is True

    await pair.operator.set_active_operator("operator")
    assert await pump(
        lambda: pair.operator.send_action({"cmd": -3}), lambda: pair.robot.get_action()
    )
    assert pair.robot.get_action()["arm"].values == {"cmd": -3}


async def test_on_robot_changed_reports_the_first_schema_too(pair):
    await pair.start_robot()
    op = Operator()
    changes = []
    op.on_robot_changed(changes.append)
    await pair.add(op, "operator")
    assert [c.identity for c in changes] == ["robot"]
    assert changes[0] is op.get_robot_participant()


async def test_a_reconnect_with_the_same_schema_keeps_the_schema_name(pair):
    await pair.start()
    name = pair.found.schema_name
    await pair.start_robot()
    assert await wait_for(lambda: pair.operator.get_robot_participant() is not None)
    found = await pair.operator.find_robot_participant()
    assert found.schema_name == name


async def test_an_expected_schema_also_guards_against_a_later_change(pair):
    pair.schema = OLD
    pair.operator_kwargs = {"robot_schema": OLD}
    await pair.start(claim=False)
    await pair.start_robot(NEW)
    assert await wait_for(lambda: pair.operator.get_robot_participant() is None)
    with pytest.raises(PortalError.RobotRejected, match="state group 'arm': fields differ"):
        await pair.operator.find_robot_participant()
