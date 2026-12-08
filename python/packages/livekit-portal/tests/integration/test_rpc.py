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

import pytest

from livekit.portal import Operator, PortalError, Robot, RpcError

from .conftest import identities, schema, wait_for, URL

pytestmark = pytest.mark.asyncio

DECLARED = schema(
    [{"name": "j", "dtype": "f32"}],
    rpcs=[{"name": "home"}, {"name": "calibrate"}],
)


async def test_a_robot_must_handle_the_rpcs_it_declares(pair):
    robot = Robot(DECLARED)
    pair._peers.append(robot)
    robot.register_rpc_method("home", lambda data: "ok")
    with pytest.raises(PortalError.RpcWithoutHandler, match="'calibrate' is declared"):
        await robot.connect(URL, pair.token("robot"))

    robot.register_rpc_method("calibrate", lambda data: "ok")
    await robot.connect(URL, pair.token("robot"))
    assert robot.identity == "robot"


async def test_a_declared_rpc_is_called_without_naming_the_robot(pair):
    pair.schema = DECLARED
    await pair.start()
    assert await pair.operator.perform_rpc("home", "now") == "home:now"
    observer = await pair.observer()
    assert await observer.perform_rpc("calibrate", json.dumps({"axis": 2})) == 'calibrate:{"axis": 2}'


async def test_a_handler_sees_who_called_and_may_be_async(pair):
    await pair.start_robot()
    seen = []

    async def handler(data):
        seen.append((data.caller_identity, data.payload))
        await asyncio.sleep(0.05)
        return f"pong:{data.payload}"

    pair.robot.register_rpc_method("ping", handler)
    op = await pair.add(Operator(), "operator")
    assert await op.perform_rpc("ping", "hi", destination="robot") == "pong:hi"
    assert seen == [("operator", "hi")]


async def test_the_robot_calls_the_active_operator_by_default(pair):
    await pair.start()
    other = await pair.add(Operator(), "other")
    for op in (pair.operator, other):
        op.register_rpc_method("confirm", lambda data, op=op: f"{op.identity}:{data.payload}")
    assert await wait_for(lambda: len(identities(pair.robot.get_operator_participants())) == 2)
    assert await pair.robot.perform_rpc("confirm", "go") == "operator:go"
    assert await pair.robot.perform_rpc("confirm", "go", destination="other") == "other:go"

    await pair.robot.set_active_operator(None)
    assert await wait_for(lambda: pair.robot.get_active_operator() is None)
    with pytest.raises(PortalError.AmbiguousPeer):
        await pair.robot.perform_rpc("confirm")
    await other.disconnect()
    assert await wait_for(lambda: identities(pair.robot.get_operator_participants()) == ["operator"])
    assert await pair.robot.perform_rpc("confirm", "go") == "operator:go"
    await pair.operator.disconnect()
    assert await wait_for(lambda: identities(pair.robot.get_operator_participants()) == [])
    with pytest.raises(PortalError.NoPeer):
        await pair.robot.perform_rpc("confirm")


async def test_handler_errors_reach_the_caller(pair):
    await pair.start()

    def refuse(data):
        raise RpcError.Error(code=1234, message="arm is not homed", data="retry")

    def crash(data):
        raise ZeroDivisionError("oops")

    pair.robot.register_rpc_method("refuse", refuse)
    pair.robot.register_rpc_method("crash", crash)
    with pytest.raises(PortalError.Rpc, match="arm is not homed"):
        await pair.operator.perform_rpc("refuse")
    with pytest.raises(PortalError.Rpc, match="handler raised ZeroDivisionError: oops"):
        await pair.operator.perform_rpc("crash")


async def test_an_unknown_or_unregistered_method_is_unsupported(pair):
    await pair.start()
    pair.robot.register_rpc_method("ping", lambda data: "pong")
    assert await pair.operator.perform_rpc("ping") == "pong"
    pair.robot.unregister_rpc_method("ping")
    for method in ("ping", "never-registered"):
        with pytest.raises(PortalError.Rpc, match="(?i)not supported"):
            await pair.operator.perform_rpc(method)


async def test_a_slow_handler_times_out_on_the_caller(pair):
    await pair.start()

    async def slow(data):
        await asyncio.sleep(3)
        return "late"

    pair.robot.register_rpc_method("slow", slow)
    with pytest.raises(PortalError.Rpc, match="(?i)timeout|timed out"):
        await pair.operator.perform_rpc("slow", response_timeout_ms=500)
