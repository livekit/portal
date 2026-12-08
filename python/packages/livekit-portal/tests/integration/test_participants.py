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

import pytest

from livekit.portal import Observer, Operator, ParticipantSchema, PortalError, Robot, Role

from .conftest import URL, wait_for


POLICY = """\
version: 2
role: operator
meta: { description: "A pick and place policy." }   # what an agent reads
rpcs:
  - name: run_task
    params: { type: object, properties: { prompt: { type: string } }, required: [prompt] }
    meta: { description: "Run the policy on a task." }
"""


def _policy() -> Operator:
    policy = Operator(schema=POLICY)
    policy.register_rpc_method("run_task", lambda data: f"ran:{data.payload}")
    return policy


async def test_an_operator_describes_itself_to_every_peer(pair):
    await pair.start(claim=False)
    await pair.add(_policy(), "policy")
    recorder = await pair.add(Observer(schema={"version": 2, "role": "observer", "meta": {"job": "record"}}), "recorder")

    for reader in (pair.robot, pair.operator, recorder):
        found = await reader.find_operator_participant("policy")
        assert (found.identity, found.role) == ("policy", Role.OPERATOR)
        assert found.get_raw_schema() == POLICY
        schema = found.get_schema()
        assert schema.meta == {"description": "A pick and place policy."}
        assert schema.rpcs["run_task"].params["required"] == ["prompt"]
        assert found.get_rpc_tool_schemas()[0]["description"] == "Run the policy on a task."

    listed = {p.identity: p for p in pair.robot.get_operator_participants()}
    assert set(listed) == {"operator", "policy"}
    plain = listed["operator"]
    assert plain.get_schema() is None and plain.get_raw_schema() is None
    assert plain.get_rpc_tool_schemas() == []

    observer = await pair.operator.find_observer_participant("recorder")
    assert observer.get_schema() == ParticipantSchema(role="observer", meta={"job": "record"}, rpcs={})
    assert [p.identity for p in recorder.get_observer_participants()] == []

    assert await pair.operator.perform_rpc("run_task", "cup", destination="policy") == "ran:cup"


async def test_a_participant_that_leaves_is_no_longer_listed(pair):
    await pair.start(claim=False)
    policy = await pair.add(_policy(), "policy")
    await pair.operator.find_operator_participant("policy")
    await policy.disconnect()
    assert await wait_for(lambda: pair.operator.get_operator_participants() == [])
    with pytest.raises(PortalError.NoParticipant, match="no operator 'policy'"):
        await pair.operator.find_operator_participant("policy", timeout=0.2)


async def test_an_operator_must_handle_the_rpcs_it_declares(pair):
    policy = Operator(schema=POLICY)
    pair._peers.append(policy)
    with pytest.raises(PortalError.RpcWithoutHandler, match="'run_task' is declared"):
        await policy.connect(URL, pair.token("policy"))
    assert policy.get_schema().rpcs.keys() == {"run_task"} and policy.get_raw_schema() == POLICY


async def test_a_robot_schema_is_not_an_operators_schema():
    robot_yaml = "version: 2\nrole: robot\nstate:\n  - { name: j, dtype: f32 }\n"
    with pytest.raises(PortalError.Schema, match="a robot's schema .`role: robot`."):
        Operator(schema=robot_yaml)
    Operator(robot_schema=robot_yaml)
    with pytest.raises(PortalError.Schema, match="`role: robot` is needed"):
        Operator(robot_schema=POLICY)
    with pytest.raises(PortalError.Schema, match="and this peer is an observer"):
        Observer(schema=POLICY)
    with pytest.raises(PortalError.Schema, match="`role` is missing"):
        Robot("version: 2\nstate:\n  - { name: j, dtype: f32 }\n")
