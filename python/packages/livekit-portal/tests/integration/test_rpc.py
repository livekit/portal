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

import asyncio
import json
import time
from dataclasses import dataclass
from typing import Annotated, List

import pytest

from livekit.portal import Observer, Operator, PortalError, Robot, Role, RpcError, RpcInvocationData

from .conftest import URL, identities, wait_for


@dataclass
class Pose:
    x: float
    y: float
    yaw: Annotated[float, "rad"] = 0.0


def _declare(robot: Robot) -> None:
    @robot.rpc
    async def move_to(x: float, y: float, speed: Annotated[float, "m/s"] = 0.1) -> str:
        """Move the end effector to (x, y), in metres."""
        await asyncio.sleep(0.01)
        return f"at {x},{y} by {speed}"

    @robot.rpc
    def follow(path: List[Pose], call: RpcInvocationData) -> dict:
        """Drive through each pose."""
        return {"reached": len(path), "by": call.caller_identity, "last": path[-1]}

    @robot.rpc
    def drive(speed: float, call: RpcInvocationData) -> float:
        """Drive at a speed."""
        if call.caller_identity != robot.get_active_operator():
            raise RpcError(RpcError.NOT_AUTHORIZED, "take control first")
        return speed

    @robot.rpc
    def refuse() -> None:
        raise RpcError(4001, "arm is not homed", "retry")

    @robot.rpc
    def crash() -> None:
        raise ZeroDivisionError("oops")


async def _started(pair, claim: bool = True):
    pair.declare = _declare
    await pair.start(claim=claim)
    return pair.found


async def test_a_declared_rpc_is_called_with_keyword_arguments(pair):
    robot = await _started(pair)
    assert await robot.call("move_to", x=0.2, y=1) == "at 0.2,1.0 by 0.1"
    assert await robot.call("move_to", x=0, y=0, speed=2) == "at 0.0,0.0 by 2.0"
    assert await robot.call("follow", path=[{"x": 1, "y": 2}, {"x": 3, "y": 4, "yaw": 1}]) == {
        "reached": 2,
        "by": "operator",
        "last": {"x": 3.0, "y": 4.0, "yaw": 1.0},
    }
    schema = robot.get_schema()
    assert schema.rpcs["move_to"].description == "Move the end effector to (x, y), in metres."
    assert "# Added by Portal from the robot's code." in robot.get_raw_schema()
    # perform_rpc stays for raw text.
    assert await pair.operator.perform_rpc("move_to", '{"x": 1, "y": 2}') == '"at 1.0,2.0 by 0.1"'


async def test_bad_arguments_are_answered_with_an_error(pair):
    robot = await _started(pair)
    with pytest.raises(PortalError.Rpc, match=r"rpc error 1500: invalid arguments for move_to: `x` must be a number"):
        await robot.call("move_to", x="far", y=1)
    with pytest.raises(PortalError.Rpc, match=r"invalid arguments for follow: `path\[0\].y` is missing"):
        await robot.call("follow", path=[{"x": 1}])
    with pytest.raises(PortalError.Rpc, match="invalid arguments for move_to: the payload is not JSON"):
        await pair.operator.perform_rpc("move_to", "far")


async def test_handler_errors_reach_the_caller(pair):
    robot = await _started(pair)
    with pytest.raises(PortalError.Rpc, match="rpc error 4001: arm is not homed"):
        await robot.call("refuse")
    with pytest.raises(PortalError.Rpc, match="rpc error 1500: handler raised ZeroDivisionError: oops"):
        await robot.call("crash")
    assert await robot.call("move_to", x=1, y=1), "the robot still answers"


async def test_an_rpc_it_does_not_declare_is_unsupported(pair):
    robot = await _started(pair)
    with pytest.raises(PortalError.Rpc, match="(?i)rpc error 1400: method not supported"):
        await robot.call("fly", to="moon")


async def test_a_handler_refuses_anyone_but_the_active_operator(pair):
    robot = await _started(pair, claim=False)
    other = await pair.add(Operator(), "other")
    observer = await pair.observer()
    refused = "rpc error 2003: take control first"
    for caller in (pair.operator, other, observer):
        with pytest.raises(PortalError.Rpc, match=refused):
            await caller.get_robot_participant().call("drive", speed=1)

    await pair.operator.set_active_operator("operator")
    assert await wait_for(lambda: pair.robot.get_active_operator() == "operator")
    assert await robot.call("drive", speed=1) == 1.0
    for caller in (other, observer):
        with pytest.raises(PortalError.Rpc, match=refused):
            await caller.get_robot_participant().call("drive", speed=1)

    await observer.set_active_operator("other")
    assert await wait_for(lambda: pair.robot.get_active_operator() == "other")
    with pytest.raises(PortalError.Rpc, match=refused):
        await robot.call("drive", speed=1)
    assert await other.get_robot_participant().call("drive", speed=2) == 2.0


async def test_two_callers_at_once(pair):
    robot = Robot(pair.schema)
    running = []

    @robot.rpc
    async def slow_echo(n: int, call: RpcInvocationData) -> str:
        running.append(call.caller_identity)
        await asyncio.sleep(0.3)
        return f"{call.caller_identity}:{n}"

    pair._peers.append(robot)
    await robot.connect(URL, pair.token("robot"))
    callers = [await pair.add(Operator(), name) for name in ("a", "b")]

    async def calls(caller):
        found = caller.get_robot_participant()
        return await asyncio.gather(*(found.call("slow_echo", n=i) for i in range(3)))

    start = time.monotonic()
    replies = await asyncio.gather(*(calls(c) for c in callers))
    assert replies == [[f"a:{i}" for i in range(3)], [f"b:{i}" for i in range(3)]]
    assert time.monotonic() - start < 1.5, "the calls ran at once"
    assert sorted(running) == ["a"] * 3 + ["b"] * 3


async def test_rpcs_are_declared_before_connect(pair):
    pair.declare = _declare
    await pair.start_robot()
    with pytest.raises(PortalError.RpcAfterConnect, match="RPCs are declared before connect"):

        @pair.robot.rpc
        def late() -> None:
            pass

    assert "late" not in pair.robot.get_schema().rpcs
    await pair.robot.disconnect()
    with pytest.raises(PortalError.RpcAfterConnect):
        pair.robot.rpc(name="late")(lambda: None)


async def test_a_reconnected_robot_still_serves_its_rpcs(pair):
    robot = await _started(pair)
    raw = robot.get_raw_schema()
    await pair.robot.disconnect()
    await pair.robot.connect(URL, pair.token("robot"))
    assert await wait_for(lambda: pair.operator.get_robot_participant() is not None)
    found = await pair.operator.find_robot_participant()
    assert found.get_raw_schema() == raw
    assert await found.call("move_to", x=1, y=2) == "at 1.0,2.0 by 0.1"


async def test_the_declared_timeout_is_how_long_a_caller_waits(pair):
    pair.declare = None
    robot = Robot(pair.schema)

    async def nap(seconds: float) -> str:
        await asyncio.sleep(seconds)
        return "awake"

    robot.rpc(name="patient", timeout=2.5)(nap)
    robot.rpc(name="hasty", timeout=1)(nap)
    pair._peers.append(robot)
    await robot.connect(URL, pair.token("robot"))
    pair.robot = robot
    op = await pair.add(Operator(), "operator")
    found = op.get_robot_participant()
    rpcs = found.get_schema().rpcs
    assert (rpcs["patient"].timeout, rpcs["hasty"].timeout) == (2.5, 1)
    assert "\"timeout\":2.5" in found.get_raw_schema()

    assert await found.call("patient", seconds=1.5) == "awake"
    start = time.monotonic()
    with pytest.raises(PortalError.Rpc, match="(?i)timeout|timed out"):
        await found.call("hasty", seconds=1.5)
    assert time.monotonic() - start < 1.45, "gave up at its own timeout"

    tools = {tool.info.name: tool for tool in found.get_rpc_tools()}
    assert await tools["patient"]({"seconds": 1.5}) == "awake"
    with pytest.raises(PortalError.Rpc, match="(?i)timeout|timed out"):
        await tools["hasty"]({"seconds": 1.5})


async def test_prefixed_tools_call_the_real_rpc(pair):
    robot = await _started(pair)
    tools = {tool.info.name: tool for tool in robot.get_rpc_tools(prefix="robot_")}
    assert set(tools) == {"robot_move_to", "robot_follow", "robot_drive", "robot_refuse", "robot_crash"}
    assert await tools["robot_move_to"]({"x": 1, "y": 2}) == "at 1.0,2.0 by 0.1"
    assert json.loads(await tools["robot_drive"]({"speed": 3})) == 3.0
    with pytest.raises(PortalError.Rpc, match="`x` must be a number"):
        await tools["robot_move_to"]({"x": "far", "y": 2})


async def test_an_operator_with_rpcs_and_no_meta(pair):
    await pair.start(claim=False)
    policy = Operator()

    @policy.rpc(timeout=5)
    async def run_task(prompt: str, call: RpcInvocationData) -> dict:
        """Run the policy on a task."""
        return {"task": prompt, "for": call.caller_identity}

    await pair.add(policy, "policy")
    for caller in (pair.operator, pair.robot):
        found = await caller.find_participant("policy")
        assert found.get_raw_schema().startswith("# Written by Portal\nversion: 2\nmeta: {}\nrpcs:\n")
        assert found.get_schema().meta == {}
        assert found.get_schema().rpcs["run_task"].timeout == 5
        assert await found.call("run_task", prompt="cup") == {"task": "cup", "for": caller.identity}


async def test_the_robot_calls_the_active_operator_by_default(pair):
    pair.declare = None
    await pair.start_robot()
    ops = []
    for name in ("operator", "other"):
        op = Operator()

        @op.rpc
        def confirm(word: str, name: str = name) -> str:
            return f"{name}:{word}"

        ops.append(await pair.add(op, name))
    await ops[0].set_active_operator("operator")
    assert await wait_for(lambda: len(identities(pair.robot.get_participants(), Role.OPERATOR)) == 2)
    payload = json.dumps({"word": "go"})
    assert await pair.robot.perform_rpc("confirm", payload) == '"operator:go"'
    assert await pair.robot.perform_rpc("confirm", payload, destination="other") == '"other:go"'

    await pair.robot.set_active_operator(None)
    assert await wait_for(lambda: pair.robot.get_active_operator() is None)
    with pytest.raises(PortalError.AmbiguousPeer):
        await pair.robot.perform_rpc("confirm", payload)
    await ops[1].disconnect()
    assert await wait_for(lambda: identities(pair.robot.get_participants(), Role.OPERATOR) == ["operator"])
    assert await pair.robot.perform_rpc("confirm", payload) == '"operator:go"'
    await ops[0].disconnect()
    assert await wait_for(lambda: identities(pair.robot.get_participants(), Role.OPERATOR) == [])
    with pytest.raises(PortalError.NoPeer):
        await pair.robot.perform_rpc("confirm")


async def test_an_observer_declares_rpcs_too(pair):
    await pair.start(claim=False)
    recorder = Observer()

    @recorder.rpc
    def mark(label: str) -> List[str]:
        return [label]

    await pair.add(recorder, "recorder")
    found = await pair.operator.find_participant("recorder")
    assert found.role == Role.OBSERVER
    assert await found.call("mark", label="take 1") == ["take 1"]


async def test_a_slow_handler_times_out_on_a_raw_call(pair):
    pair.declare = None
    robot = Robot(pair.schema)

    @robot.rpc
    async def slow() -> str:
        await asyncio.sleep(3)
        return "late"

    pair._peers.append(robot)
    await robot.connect(URL, pair.token("robot"))
    op = await pair.add(Operator(), "operator")
    with pytest.raises(PortalError.Rpc, match="(?i)timeout|timed out"):
        await op.perform_rpc("slow", response_timeout_ms=500)
