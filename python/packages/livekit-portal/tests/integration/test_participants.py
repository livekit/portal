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

from livekit.portal import Observer, Operator, PortalError, Role, RpcInvocationData

from .conftest import identities, wait_for

META = {"description": "A pick and place policy.", "skills": ["pick", "place"]}


async def test_a_participant_is_listed_with_its_role_and_schema(pair):
    await pair.start(claim=False)
    lists = []
    pair.robot.on_participants_changed(lists.append)
    policy = Operator(meta=META)

    @policy.rpc
    def run_task(prompt: str, call: RpcInvocationData) -> str:
        """Run the policy on a task."""
        return prompt

    await pair.add(policy, "policy", find=False)
    await pair.add(Observer(), "recorder", find=False)

    found = await pair.robot.find_participant("policy")
    assert (found.identity, found.role) == ("policy", Role.OPERATOR)
    assert found.get_raw_schema() == policy.get_raw_schema()
    assert found.get_schema().meta == META
    assert found.get_schema().rpcs["run_task"].params["required"] == ["prompt"]
    assert found.get_rpc_tool_schemas()[0]["description"] == "Run the policy on a task."
    everyone = ["operator", "policy", "recorder"]
    assert await wait_for(lambda: lists and identities(lists[-1]) == everyone)
    roles = [p.role for p in pair.robot.get_participants()]
    assert roles == [Role.OPERATOR, Role.OPERATOR, Role.OBSERVER]
    with pytest.raises(PortalError.NoParticipant, match="'nobody'"):
        await pair.robot.find_participant("nobody", timeout=0.2)
