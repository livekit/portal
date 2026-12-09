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

from .conftest import FOREVER_MS, group, pump, schema, wait_for


# One value of each dtype, at an edge of its range.
EDGES = {
    "f64": 1.0000000001,
    "f32": 0.5,
    "i32": -(2**31),
    "i16": -(2**15),
    "i8": -128,
    "u32": 2**32 - 1,
    "u16": 2**16 - 1,
    "u8": 255,
    "bool": True,
}
EVERY = {"rate": 200, "max_age_ms": FOREVER_MS}
ROBOT = schema(
    [group("all", {f"s_{d}": d for d in EDGES}, **EVERY)],
    [group("all", {f"a_{d}": d for d in EDGES}, **EVERY)],
)
STATE = {f"s_{d}": v for d, v in EDGES.items()}
ACTION = {f"a_{d}": v for d, v in EDGES.items()}


def _same(got: dict, sent: dict) -> bool:
    return got == sent and all(type(got[n]) is type(v) for n, v in sent.items())


async def test_state_and_actions_keep_each_value_and_its_python_type(pair):
    pair.schema = ROBOT
    await pair.start(claim=False)
    changes, states, actions = [], [], []
    pair.operator.on_active_operator_changed(changes.append)
    pair.operator.on_state(states.append)
    pair.robot.on_action(actions.append)
    await pair.robot.set_active_operator("operator")
    assert pair.robot.get_active_operator() == "operator"
    assert await wait_for(lambda: changes == ["operator"])

    assert await pump(lambda: pair.robot.send_state(STATE), lambda: states)
    assert await pump(lambda: pair.operator.send_action(ACTION), lambda: actions)
    assert states[0].group == "all" and _same(states[0].values, STATE), states[0].values
    assert _same(pair.operator.get_state("all").values, STATE)
    assert _same(pair.operator.get_observation().state, STATE)
    action = actions[0]
    assert (action.group, action.sender, action.active) == ("all", "operator", True)
    assert _same(action.values, ACTION), action.values
    assert _same(pair.robot.get_action()["all"].values, ACTION)
