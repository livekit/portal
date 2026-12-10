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
import json
from dataclasses import dataclass
from typing import List, Optional

import pytest

from livekit.portal import Operator, Robot, RpcError, RpcInvocationData

from .conftest import BASIC


@dataclass
class Pose:
    x: float
    y: float


def _declare(robot: Robot) -> None:
    @robot.rpc
    def follow(path: List[Pose], call: RpcInvocationData) -> dict:
        """Drive through each pose."""
        return {"reached": len(path), "by": call.caller_identity, "last": path[-1]}

    @robot.rpc
    def refuse() -> None:
        raise RpcError(4001, "arm is not homed", "retry")

    arrived: list = []
    both = asyncio.Event()

    @robot.rpc
    async def meet(n: int) -> int:
        """Returns once two calls are in: calls run at once."""
        arrived.append(n)
        if len(arrived) == 2:
            both.set()
        await asyncio.wait_for(both.wait(), 5)
        return n


async def test_rpcs_declared_in_python_are_called_across_the_room(pair):
    pair.declare = _declare
    policy = Operator()

    @policy.rpc
    def run_task(prompt: str, call: RpcInvocationData) -> str:
        return f"{call.caller_identity}:{prompt}"

    await pair.start(claim=False)
    await pair.add(policy, "policy", find=False)
    robot = pair.found
    reply = await robot.call("follow", path=[{"x": 1, "y": 2}])
    assert reply == {"reached": 1, "by": "operator", "last": {"x": 1.0, "y": 2.0}}
    assert await pair.operator.perform_rpc("follow", '{"path": [{"x": 0, "y": 0}]}') == (
        '{"reached": 1, "by": "operator", "last": {"x": 0.0, "y": 0.0}}'
    )
    with pytest.raises(RpcError, match="rpc error 4001: arm is not homed") as refused:
        await robot.call("refuse")
    assert (refused.value.code, refused.value.data) == (4001, "retry")
    assert await asyncio.gather(robot.call("meet", n=1), robot.call("meet", n=2)) == [1, 2]

    found = await pair.robot.find_participant("policy")
    assert await found.call("run_task", prompt="cup") == "robot:cup"


async def test_the_robots_rpcs_are_livekit_agents_tools(pair):
    from livekit.agents import llm
    from livekit.agents.llm.utils import prepare_function_arguments

    def declare(robot: Robot) -> None:
        @robot.rpc
        def move_to(x: float, label: str = "", path: Optional[List[Pose]] = None) -> str:
            """Move."""
            return f"at {x}"

        @robot.rpc
        def stop() -> dict:
            """Stop now."""
            return {"stopped": True}

    pair.schema, pair.declare = BASIC, declare
    await pair.start(claim=False)
    robot = pair.found
    schemas = robot.get_rpc_tool_schemas(prefix="robot_")
    assert [s["name"] for s in schemas] == ["robot_move_to", "robot_stop"]
    assert schemas[1] == {"name": "robot_stop", "description": "Stop now.", "parameters": {"type": "object", "properties": {}}}
    assert robot.get_rpc_tool_schemas()[0]["name"] == "move_to"

    tools = robot.get_rpc_tools(prefix="robot_")
    assert [t.info.name for t in tools] == ["robot_move_to", "robot_stop"]
    context = llm.ToolContext(tools)
    for provider in ("openai", "anthropic", "google", "aws"):
        assert len(context.parse_function_tools(provider)) == 2
    arguments = {"x": 1, "path": [{"x": 1, "y": 2}]}
    assert prepare_function_arguments(fnc=tools[0], json_arguments=json.dumps(arguments)) == ((arguments,), {})
    # A tool returns a string reply as the string, anything else as its JSON.
    assert [await tools[0]({"x": 1}), await tools[1]({})] == ["at 1.0", '{"stopped":true}']
