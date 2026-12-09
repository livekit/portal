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
import io
import json
import types

import pytest

from livekit.portal import CodeEnvironment, Observer, Operator, Robot
from livekit.portal._code_environment import serve_mcp

from .conftest import FOREVER_MS, URL, group, schema, wait_for


ROBOT = schema(
    [group("arm", {"j": "f32"}, rate=100)],
    [group("arm", {"a": "f32"}, rate=100, max_age_ms=FOREVER_MS)],
)


def _declare(robot: Robot) -> None:
    @robot.rpc
    def move_to(x: float, y: float) -> str:
        """Move the end effector to (x, y), metres."""
        return f"move_to:{x},{y}"

    @robot.rpc
    def home() -> str:
        return "home"

    async def nap(seconds: float) -> str:
        await asyncio.sleep(seconds)
        return "awake"

    robot.rpc(name="patient", timeout=2.5)(nap)
    robot.rpc(name="hasty", timeout=1)(nap)


@pytest.fixture
async def env(pair):
    def double(x: float) -> float:
        """Twice x."""
        return 2 * x

    async def halve(x: float) -> float:
        """Half x."""
        return x / 2

    pair.schema = ROBOT
    pair.declare = _declare
    await pair.start_robot()
    environment = CodeEnvironment(tools=[double, halve], context=["The gripper is fragile."])
    await environment.connect(URL, pair.token("agent"))
    yield environment
    await environment.disconnect()


def _values(result) -> list:
    return [(output.type, output.value) for output in result.outputs]


async def test_the_agent_plans_from_the_schema_and_the_prompt(env, pair):
    assert env.identity == "agent"
    assert "move_to" in env.get_robot_schema()
    prompt = env.get_system_prompt()
    assert "The gripper is fragile." in prompt and "- double(x: float) -> float: Twice x." in prompt
    assert "- async halve(x: float) -> float: Half x." in prompt
    assert [tool["name"] for tool in env.get_tool_schemas()] == [
        "get_robot_schema", "run_code", "get_outputs", "interrupt",
    ]
    planned = await env.call_tool("get_robot_schema")
    assert planned.outputs[0].value == env.get_robot_schema() and not planned.running


async def test_code_keeps_its_state_and_returns_what_it_pushes(env):
    assert _values(await env.run_code("x = double(20.5)")) == []
    assert _values(await env.run_code("print(await halve(x))")) == [("text", "20.5")]
    result = await env.run_code('print("x is", x)\nsend_output({"x": x})\nx')
    assert _values(result) == [("text", "x is 41.0"), ("json", {"x": 41.0})] and not result.running

    schema_out = await env.run_code("send_output(operator.get_robot_participant().get_schema())")
    assert schema_out.outputs[0].value["state"]["arm"]["fields"]["j"]["dtype"] == "f32"

    image = await env.run_code(
        'import numpy as np\nsend_output(np.full((4, 6, 3), 200, dtype=np.uint8), name="front")'
    )
    (frame,) = image.outputs
    assert (frame.type, frame.name) == ("image", "front") and frame.mime.startswith("image/")
    assert len(frame.data) > 20 and frame.to_json()["data"]


async def test_an_error_comes_back_as_a_traceback(env):
    (error,) = (await env.run_code("y = 1\nraise ValueError('bad')")).outputs
    assert error.type == "error"
    assert 'File "<run 1>", line 2' in error.value and "ValueError: bad" in error.value
    assert _values(await env.run_code("print(y)")) == [("text", "1")], "the session survives"
    (syntax,) = (await env.run_code("def (")).outputs
    assert syntax.type == "error" and "SyntaxError" in syntax.value


async def test_the_robots_rpcs_are_functions(env):
    called = await env.run_code("send_output(await robot.move_to(x=0.2, y=0.1))\nprint(await robot.home())")
    assert _values(called) == [("text", "move_to:0.2,0.1"), ("text", "home")]
    (missing,) = (await env.run_code("await robot.move_to(x=0.2)")).outputs
    assert "TypeError: move_to() missing required argument 'y'" in missing.value
    (unknown,) = (await env.run_code("await robot.fly()")).outputs
    assert "declares no RPC 'fly'; it declares: move_to, home, patient, hasty" in unknown.value
    described = await env.run_code("print(robot.move_to.__doc__)\nprint(dir(robot))")
    assert described.outputs[0].value == "Move the end effector to (x, y), metres."
    assert described.outputs[-1].value == "['hasty', 'home', 'move_to', 'patient']"


async def test_another_operators_rpcs_are_functions(env, pair):
    policy = Operator(meta={"description": "Pi0 policy"})

    @policy.rpc
    def run_task(prompt: str) -> str:
        """Run a task."""
        return f"ran:{prompt}"

    await pair.add(policy, "policy")
    code = """
policy = await operator.find_participant("policy")
send_output(policy)
print(list(operators), await operators["policy"].run_task(prompt="cup"))
"""
    described, printed = (await env.run_code(code)).outputs
    assert set(described.value) == {"identity", "role", "schema"}
    assert (described.value["identity"], described.value["role"]) == ("policy", "operator")
    assert described.value["schema"]["meta"] == {"description": "Pi0 policy"}
    assert described.value["schema"]["rpcs"]["run_task"]["description"] == "Run a task."
    assert printed.value == "['policy'] ran:cup"


async def test_operators_follow_joins_and_leaves_and_leave_observers_out(env, pair):
    plain = await pair.add(Operator(), "human")
    await pair.add(Observer(meta={"job": "record"}), "recorder")
    code = """
while len(operator.get_participants()) < 2:
    await asyncio.sleep(0.02)
for p in operator.get_participants():
    send_output(p)
print(list(operators), dir(operators["human"]))
"""
    human, recorder, printed = (await env.run_code(code)).outputs
    assert human.value == {"identity": "human", "role": "operator", "schema": {"meta": {}, "rpcs": {}}}
    assert recorder.value["role"] == "observer" and recorder.value["schema"]["meta"] == {"job": "record"}
    assert printed.value == "['human'] []"

    await plain.disconnect()
    code = """
while "human" in operators:
    await asyncio.sleep(0.02)
print(list(operators))
"""
    (printed,) = (await env.run_code(code, wait_s=10)).outputs
    assert printed.value == "[]"


async def test_the_code_drives_and_observes_the_robot(env, pair):
    async def stream() -> None:
        while True:
            pair.robot.send_state({"j": 0.5})
            await asyncio.sleep(0.01)

    streaming = asyncio.ensure_future(stream())
    try:
        code = """
await operator.set_active_operator(operator.identity)
obs = None
while obs is None:
    obs = operator.get_observation()
    await asyncio.sleep(0.02)
send_output(obs)
for _ in range(50):
    operator.send_action({"a": 2.0})
    await asyncio.sleep(0.01)
"""
        (observed,) = (await env.run_code(code)).outputs
        assert observed.value["groups"] == {"arm": {"j": 0.5}}
        assert await wait_for(lambda: "arm" in pair.robot.get_action())
        assert pair.robot.get_action()["arm"].values == {"a": 2.0}
        assert pair.robot.get_action()["arm"].sender == "agent"
    finally:
        streaming.cancel()


async def test_a_long_run_is_read_in_parts_and_interrupted(env):
    waiting = "n = 0\nwhile True:\n    n += 1\n    print(n)\n    await asyncio.sleep(0.05)"
    first = await env.run_code(waiting, wait_s=0.3)
    assert first.running and first.outputs and first.outputs[0].value == "1"
    refused = await env.run_code("print('no')")
    assert refused.running and "a run is still going" in refused.outputs[0].value
    more = await env.get_outputs(wait_s=0.2)
    assert more.running and int(more.outputs[0].value) == int(first.outputs[-1].value) + 1
    stopped = await env.interrupt()
    assert not stopped.running and _values(stopped)[-1] == ("error", "interrupted")
    kept = await env.run_code("print(n > 3)")
    assert _values(kept) == [("text", "True")]

    busy = await env.run_code("m = 0\nwhile True:\n    m += 1", wait_s=0.2)
    assert busy.running and busy.outputs == []
    stopped = await env.interrupt()
    assert not stopped.running and _values(stopped) == [("error", "interrupted")]
    assert _values(await env.run_code("print(m > 0)")) == [("text", "True")]


async def test_a_blocked_run_is_interrupted_and_cannot_read_the_parents_messages(env):
    blocked = await env.run_code("import time\ntime.sleep(30)", wait_s=0.2)
    assert blocked.running
    stopped = await env.interrupt()
    assert not stopped.running and _values(stopped) == [("error", "interrupted")]

    asked = await env.run_code("import sys\nprint(repr(sys.stdin.read()))")
    assert _values(asked) == [("text", "''")]


async def test_a_run_stops_when_the_parent_goes_away(env):
    driving = await env.run_code("while True:\n    await asyncio.sleep(0.02)", wait_s=0.2)
    assert driving.running
    process = env._process
    process.stdin.close()
    assert await asyncio.wait_for(process.wait(), 5) == 0


async def test_an_interrupt_stops_what_a_run_left_going(env):
    code = (
        "async def drive():\n    while True:\n        await asyncio.sleep(0.01)\n"
        "driving = asyncio.ensure_future(drive())"
    )
    assert not (await env.run_code(code)).running
    await env.interrupt()
    # The cancel lands on the worker's loop a moment later.
    for _ in range(100):
        if _values(await env.run_code("print(driving.cancelled())")) == [("text", "True")]:
            return
    pytest.fail("the task a run left going was not cancelled")


async def test_an_output_too_large_to_read_ends_the_environment(pair, monkeypatch):
    from livekit.portal import _code_environment

    monkeypatch.setattr(_code_environment, "_LINE_LIMIT", 10_000)
    pair.schema = ROBOT
    await pair.start_robot()
    environment = CodeEnvironment()
    await environment.connect(URL, pair.token("agent"))
    try:
        flooded = await environment.run_code("send_output('x' * 20_000)")
        assert flooded.outputs[-1].type == "error" and not flooded.running
        with pytest.raises(RuntimeError, match="not connected"):
            await environment.run_code("print('hi')", wait_s=1)
    finally:
        await environment.disconnect()


async def test_a_loop_cannot_flood_the_agent(env):
    flood = await env.run_code("for i in range(1500):\n    send_output(i)\nprint('end')")
    assert len(flood.outputs) == 1001 and flood.outputs[999].value == 999
    assert flood.outputs[-1].value.startswith("501 more outputs were dropped")
    assert _values(await env.run_code("print('ok')")) == [("text", "ok")]

    code = "import numpy as np\nfor _ in range(40):\n    send_output(np.zeros((4, 4, 3), np.uint8))"
    images = await env.run_code(code)
    assert [output.type for output in images.outputs] == ["image"] * 32 + ["text"]


async def test_outputs_go_once_to_whoever_asked_first(env):
    await env.run_code("print('a')\nawait asyncio.sleep(0.4)\nprint('b')", wait_s=0.1)
    first, second = await asyncio.gather(env.get_outputs(wait_s=5), env.get_outputs(wait_s=5))
    assert _values(first) == [("text", "b")] and second.outputs == [] and not second.running


def _context(agent, updates: list):
    """What an agent session hands a tool: its agent, and `update` recorded."""
    from livekit.agents import RunContext

    class Recorded(RunContext):
        async def update(self, message, **_):
            updates.append(message)

    context = object.__new__(Recorded)
    context._session = types.SimpleNamespace(current_agent=agent)
    return context


async def _call(tool, arguments: dict, context) -> str:
    from livekit.agents.llm.utils import _prepare_function_arguments

    args, kwargs = _prepare_function_arguments(fnc=tool, args_dict=arguments, call_ctx=context)
    return await tool(*args, **kwargs)


def _agent_tools(env):
    from livekit.agents import Agent

    tools = {tool.info.name: tool for tool in env.get_tools()}
    updates: list = []
    agent = Agent(instructions="x", tools=list(tools.values()))
    return tools, agent, updates, _context(agent, updates)


async def test_the_tools_are_livekit_agents_tools(env):
    pytest.importorskip("livekit.agents")
    from livekit.agents.llm import ImageContent

    tools = {tool.info.name: tool for tool in env.get_tools()}
    assert list(tools) == ["get_robot_schema", "run_code", "get_outputs", "interrupt"]
    ran = json.loads(await tools["run_code"](raw_arguments={"code": "print(double(21))"}))
    assert ran == {"outputs": [{"type": "text", "value": "42"}], "running": False}
    schema = json.loads(await tools["get_robot_schema"](raw_arguments={}))
    assert "rpcs" in schema["outputs"][0]["value"]

    # Called by an agent session: every output goes into the chat, in order.
    tools, agent, updates, context = _agent_tools(env)
    code = (
        'import numpy as np\nprint("before")\n'
        'send_output(np.full((4, 6, 3), 200, dtype=np.uint8), name="front")\nsend_output({"j": 1})'
    )
    assert await _call(tools["run_code"], {"code": code}, context) == (
        "3 outputs, in the message after this one. Done."
    )
    assert updates == [], "a quick run keeps the agent waiting for it"
    (message,) = [item for item in agent.chat_ctx.items if item.type == "message"]
    assert message.role == "user"
    kinds = [type(c).__name__ if isinstance(c, ImageContent) else c for c in message.content]
    assert kinds == ["Outputs from the code environment:", "before", "image 1: front ts=None", "ImageContent", '{"j": 1}']
    assert message.content[3].image.startswith("data:image/")
    assert await _call(tools["run_code"], {"code": "x = 1"}, context) == "No outputs. Done."


async def test_a_long_run_frees_the_agent_and_its_outputs_come_back(env):
    pytest.importorskip("livekit.agents")
    tools, agent, updates, context = _agent_tools(env)
    code = 'import asyncio\nprint("start")\nawait asyncio.sleep(4)\nprint("end")'
    call = asyncio.ensure_future(_call(tools["run_code"], {"code": code}, context))
    assert await wait_for(lambda: updates or call.done(), timeout_s=10)
    # Freed while the run goes on: the run sleeps 4 s, the release comes at 2 s.
    assert updates and not call.done(), "the agent was released before the run ended"
    assert updates[0].startswith("1 output, in the message after this one. Still running.")

    peek = await asyncio.wait_for(_call(tools["get_outputs"], {"wait_s": 0}, context), 5)
    assert peek == "No outputs. Still running.", "a read while it runs does not wait for the end"
    assert await asyncio.wait_for(call, 15) == "1 output, in the message after this one. Done."
    said = [item.content[1:] for item in agent.chat_ctx.items if item.type == "message"]
    assert said == [["start"], ["end"]]


async def test_an_interrupt_ends_a_released_run(env):
    pytest.importorskip("livekit.agents")
    tools, _, updates, context = _agent_tools(env)
    code = "import asyncio\nawait asyncio.sleep(60)"
    call = asyncio.ensure_future(_call(tools["run_code"], {"code": code}, context))
    assert await wait_for(lambda: updates, timeout_s=10)
    await _call(tools["interrupt"], {}, context)
    assert (await asyncio.wait_for(call, 10)).endswith("Done.")


async def test_the_tools_are_served_over_mcp(env):
    requests = [
        {"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {"protocolVersion": "2025-06-18"}},
        {"jsonrpc": "2.0", "method": "notifications/initialized"},
        {"jsonrpc": "2.0", "id": 2, "method": "tools/list"},
        {"jsonrpc": "2.0", "id": 3, "method": "tools/call",
         "params": {"name": "run_code", "arguments": {"code": "print(double(4))\n1/0"}}},
        {"jsonrpc": "2.0", "id": 4, "method": "tools/call", "params": {"name": "nope"}},
        {"jsonrpc": "2.0", "id": 5, "method": "resources/list"},
    ]
    stdin = io.StringIO("not json\n" + "".join(json.dumps(request) + "\n" for request in requests))
    stdout = io.StringIO()
    await serve_mcp(env, stdin, stdout)
    replies = {reply["id"]: reply for reply in map(json.loads, stdout.getvalue().splitlines())}
    assert set(replies) == {None, 1, 2, 3, 4, 5} and replies[None]["error"]["code"] == -32700
    assert "run_code" in replies[1]["result"]["instructions"]
    assert [tool["name"] for tool in replies[2]["result"]["tools"]][1] == "run_code"
    assert replies[2]["result"]["tools"][1]["inputSchema"]["required"] == ["code"]
    ran = replies[3]["result"]
    assert ran["isError"] and ran["content"][0] == {"type": "text", "text": "8"}
    assert "ZeroDivisionError" in ran["content"][1]["text"]
    assert replies[4]["result"]["isError"] and replies[5]["error"]["code"] == -32601


async def test_a_room_without_a_robot_fails_to_start(pair):
    environment = CodeEnvironment(find_timeout=0.5)
    with pytest.raises(RuntimeError, match="did not start: NoRobot"):
        await environment.connect(URL, pair.token("agent"))
    with pytest.raises(RuntimeError, match="not connected"):
        await environment.run_code("1")


async def test_the_schema_is_gone_after_a_disconnect(env):
    assert env.get_robot_schema()
    await env.disconnect()
    with pytest.raises(RuntimeError, match="no robot"):
        env.get_robot_schema()
