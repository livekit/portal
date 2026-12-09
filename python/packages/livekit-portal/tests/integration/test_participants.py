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

from livekit.portal import Observer, Operator, ParticipantSchema, PortalError, Role, RpcInvocationData

from .conftest import identities, wait_for

META = {"description": "A pick and place policy.", "skills": ["pick", "place"]}


def _policy(meta: dict = META) -> Operator:
    policy = Operator(meta=meta)

    @policy.rpc
    def run_task(prompt: str, call: RpcInvocationData) -> str:
        """Run the policy on a task."""
        return f"ran:{prompt}"

    return policy


async def test_an_operators_meta_reaches_every_peer(pair):
    await pair.start(claim=False)
    policy = await pair.add(_policy(), "policy")
    recorder = await pair.add(Observer(meta={"job": "record"}), "recorder")

    for reader in (pair.robot, pair.operator, recorder):
        found = await reader.find_participant("policy")
        assert (found.identity, found.role) == ("policy", Role.OPERATOR)
        assert found.get_raw_schema() == policy.get_raw_schema()
        assert found.get_raw_schema().startswith('# Written by Portal\nversion: 2\nmeta: {"description"')
        schema = found.get_schema()
        assert schema.meta == META
        assert schema.rpcs["run_task"].params["required"] == ["prompt"]
        assert found.get_rpc_tool_schemas()[0]["description"] == "Run the policy on a task."

    found = await pair.operator.find_participant("policy")
    assert await found.call("run_task", prompt="cup") == "ran:cup"


async def test_a_peer_with_no_meta_and_no_rpcs_is_listed_with_an_empty_schema(pair):
    await pair.start(claim=False)
    await pair.add(_policy(), "policy")
    recorder = await pair.add(Observer(meta={"job": "record"}), "recorder")
    assert await wait_for(lambda: identities(pair.robot.get_participants()) == ["operator", "policy", "recorder"])

    listed = {p.identity: p for p in pair.robot.get_participants()}
    plain = listed["operator"]
    assert plain.role == Role.OPERATOR
    assert plain.get_schema() == ParticipantSchema(meta={}, rpcs={})
    assert plain.get_raw_schema() == pair.operator.get_raw_schema() == "# Written by Portal\nversion: 2\nmeta: {}\n"
    assert plain.get_rpc_tool_schemas() == []
    assert listed["recorder"].role == Role.OBSERVER
    assert listed["recorder"].get_schema() == ParticipantSchema(meta={"job": "record"}, rpcs={})
    # This peer is never in its own list, and the robot is in no one's.
    assert identities(recorder.get_participants()) == ["operator", "policy"]
    assert "robot" not in identities(pair.operator.get_participants())


@pytest.mark.parametrize("role", [Operator, Observer])
async def test_find_participant_finds_either_role(pair, role):
    await pair.start(claim=False)
    other = await pair.add(role(meta={"n": 1}), "other", find=False)
    found = await pair.operator.find_participant("other")
    assert (found.identity, found.role) == ("other", other.role)
    assert found.get_schema().meta == {"n": 1}
    assert (await pair.robot.find_participant("other")).identity == "other"


async def test_find_participant_times_out_with_no_participant(pair):
    await pair.start(claim=False)
    with pytest.raises(PortalError.NoParticipant, match="'nobody'"):
        await pair.operator.find_participant("nobody", timeout=0.2)
    with pytest.raises(PortalError.NoParticipant):
        await pair.robot.find_participant("robot", timeout=0.2)


async def test_a_participant_that_leaves_is_no_longer_listed(pair):
    await pair.start(claim=False)
    policy = await pair.add(_policy(), "policy")
    await pair.operator.find_participant("policy")
    await policy.disconnect()
    assert await wait_for(lambda: pair.operator.get_participants() == [])
    with pytest.raises(PortalError.NoParticipant, match="'policy'"):
        await pair.operator.find_participant("policy", timeout=0.2)


async def test_on_participants_changed_follows_joins_leaves_and_schemas(pair):
    await pair.start(claim=False)
    seen: list = []
    pair.operator.on_participants_changed(seen.append)

    def latest() -> dict:
        return {p.identity: p.get_schema().meta for p in seen[-1]} if seen else None

    policy = await pair.add(_policy(), "policy", find=False)
    # Listed only once its schema has arrived: every list carries it.
    assert await wait_for(lambda: latest() == {"policy": META})
    assert all(p.get_schema().meta == META for snapshot in seen for p in snapshot)
    assert all(p.role == Role.OPERATOR for snapshot in seen for p in snapshot)

    await pair.add(Observer(), "recorder", find=False)
    assert await wait_for(lambda: latest() == {"policy": META, "recorder": {}})
    assert [p.role for p in seen[-1]] == [Role.OPERATOR, Role.OBSERVER]

    await policy.disconnect()
    assert await wait_for(lambda: latest() == {"recorder": {}})

    # Back under the same identity with another schema.
    await pair.add(_policy({"version": "v2"}), "policy", find=False)
    assert await wait_for(lambda: latest() == {"policy": {"version": "v2"}, "recorder": {}})
    assert all("robot" not in identities(snapshot) for snapshot in seen)
    assert identities(seen[-1]) == identities(pair.operator.get_participants())


async def test_the_robot_hears_participants_change_too(pair):
    await pair.start(claim=False)
    seen: list = []
    pair.robot.on_participants_changed(lambda participants: seen.append(identities(participants)))
    observer = await pair.add(Observer(), "recorder", find=False)
    assert await wait_for(lambda: seen and seen[-1] == ["operator", "recorder"])
    await observer.disconnect()
    assert await wait_for(lambda: seen[-1] == ["operator"])


async def test_an_operator_stores_its_schema_with_its_rpcs(pair):
    policy = _policy()
    stored = policy.get_raw_schema()
    assert policy.get_schema().rpcs.keys() == {"run_task"} and policy.get_schema().meta == META
    await pair.add(policy, "policy", find=False)
    assert policy.get_raw_schema() == stored
