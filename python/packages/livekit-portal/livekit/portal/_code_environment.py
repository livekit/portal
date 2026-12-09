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
import base64
import inspect
import json
import os
import pkgutil
import sys
import textwrap
from dataclasses import dataclass, field
from typing import Any, Callable, Dict, List, Optional, Sequence, Union

# One line holds a whole camera frame.
_LINE_LIMIT = 64 * 1024 * 1024
_INTERRUPT_WAIT_S = 5.0
# What one read returns at most. Generous for a deliberate run; a loop that
# pushes on every iteration hits them and is told so.
_MAX_OUTPUTS = 1000
_MAX_IMAGES = 32
_MAX_TEXT_CHARS = 1_000_000

_LIMITS = f"{_MAX_OUTPUTS} outputs, {_MAX_IMAGES} images and {_MAX_TEXT_CHARS:,} characters"

SYSTEM_PROMPT = """\
You control a physical robot by writing Python that runs in a live code environment
connected to it. Code you run moves real hardware.

Tools
- get_robot_schema(): returns the robot's schema as yaml. It lists the state and action
  groups with their fields, units and rates, the cameras, the views, and the RPCs the
  robot offers with their descriptions and parameters. Call it first and plan from it.
- run_code(code): runs Python in the environment and returns {outputs, running} when it
  ends. A run still going after a few seconds returns what it has produced so far, with
  running true.
- get_outputs(wait_s): returns the outputs produced since your last read of a run that
  is still going.
- interrupt(): stops the run, and any task it started that is still going. Variables are
  kept.

The environment
- It is one long-lived Python session. Variables, imports and functions persist between
  runs. Top-level await works. Only one run at a time.
- operator: a connected Portal operator.
    operator.get_observation(view)    newest synchronized observation of a view, or None
      .groups[name].values            dict of field -> value
      .frames[name]                   camera frame
    operator.get_video_frame(name)    newest frame of one camera
    operator.add_view(name=, rate=, include=[...])
    operator.send_action({field: value})   one action; send at the group's rate to keep moving
    operator.get_robot_participant().get_schema()   the parsed schema, for code
    operator.get_participants()   the other operators and observers: .identity, .role, .get_schema()
- robot: one async method per RPC in the schema, called with keyword arguments,
  for example `await robot.move_to(x=0.2, y=0.1)`. help(robot.move_to) shows its description.
- operators: the other operators in the room, by identity. Each has one async method per
  RPC it declared, for example `await operators["policy-v1"].run_task(prompt="...")`.
- send_output(value): the only way to see a value. Text, numbers, dicts, camera frames
  and observations are accepted. A frame comes back to you as an image.

Outputs
- You see only what the code prints or passes to send_output, and the traceback of an
  uncaught error. The value of the last line is not returned.
- Send what you need to decide the next step, not everything. Do not send a frame on
  every iteration of a loop. One read returns at most {limits};
  the rest is dropped and counted.

How to work
- Read the schema, then look before you act: send an observation and a camera frame.
- Prefer the robot's RPCs for whole motions. Use send_action only when you need direct
  control, and keep sending at the group's rate: when actions stop, the robot stops.
- The robot takes actions from one active operator. Before sending actions, check
  operator.get_active_operator() and claim control with
  `await operator.set_active_operator(operator.identity)`. To let another operator drive,
  such as a policy, set it active, call its RPC, and take control back when it is done.
- Move in small steps, and check the state or a frame after each one before continuing.
- Put your own loops, conditions and checks in the code instead of asking for one step
  per run.
- If a run is going wrong, interrupt it. Interrupting stops your code, not the robot: a
  motion started by an RPC may continue. If the schema describes a stop or emergency
  stop, call it.
- Respect the limits and units in the schema and in the user's notes.

Additional tools in the environment
{tools}

Notes from the user
{context}
"""

_RELEASE_S = 2.0
_STILL_RUNNING = (
    "Its later outputs come back when it ends; until then you can talk to the user, read "
    "them with get_outputs, or stop it with interrupt."
)

TOOL_SCHEMAS: List[Dict[str, Any]] = [
    {
        "name": "get_robot_schema",
        "description": "The robot's schema as yaml: its state and action groups, cameras, views "
        "and RPCs, with their descriptions. Call it first and plan from it.",
        "parameters": {"type": "object", "properties": {}},
    },
    {
        "name": "run_code",
        "description": "Run Python in the robot's code environment. Variables persist between "
        "runs and top-level await works. Returns the outputs the code pushed with print or "
        "send_output once it ends, or after a few seconds with running true.",
        "parameters": {
            "type": "object",
            "properties": {"code": {"type": "string", "description": "The Python to run."}},
            "required": ["code"],
        },
    },
    {
        "name": "get_outputs",
        "description": "The outputs a run that is still going has pushed since the last read, "
        "and whether it is still running after wait_s seconds.",
        "parameters": {
            "type": "object",
            "properties": {
                "wait_s": {
                    "type": "number",
                    "description": "Seconds to wait for the run to end. Default 30.",
                },
            },
        },
    },
    {
        "name": "interrupt",
        "description": "Stop the current run, and any task a run started that is still going. "
        "Variables are kept. A motion the robot started from an RPC may continue.",
        "parameters": {"type": "object", "properties": {}},
    },
]


@dataclass(frozen=True)
class Output:
    """One thing a run pushed. `type` is `text`, `json`, `image` or `error`."""

    type: str
    value: Any = None
    """The text, the JSON value, or the traceback."""
    name: Optional[str] = None
    """Image only: the camera, when known."""
    ts: Optional[int] = None
    """Image only: the frame's timestamp, in microseconds on the robot's clock."""
    mime: Optional[str] = None
    data: Optional[bytes] = field(default=None, repr=False)
    """Image only: the encoded image."""

    def to_json(self) -> Dict[str, Any]:
        if self.type != "image":
            return {"type": self.type, "value": self.value}
        encoded = base64.b64encode(self.data or b"").decode("ascii")
        return {"type": "image", "name": self.name, "ts": self.ts, "mime": self.mime, "data": encoded}

    @classmethod
    def _from_item(cls, item: Dict[str, Any]) -> "Output":
        if item["type"] != "image":
            return cls(item["type"], item["value"])
        data = base64.b64decode(item["data"])
        return cls("image", name=item["name"], ts=item["ts"], mime=item["mime"], data=data)


@dataclass(frozen=True)
class RunResult:
    outputs: List[Output]
    running: bool
    """The run is still going: read the rest with `get_outputs`."""

    def to_json(self) -> Dict[str, Any]:
        return {"outputs": [output.to_json() for output in self.outputs], "running": self.running}


def _tool_spec(tool: Callable[..., Any]) -> Dict[str, str]:
    name = getattr(tool, "__name__", None)
    if not callable(tool) or not name or not name.isidentifier():
        raise TypeError(f"a tool is a named function, not {tool!r}")
    module, qualname = tool.__module__, tool.__qualname__
    if module != "__main__" and "<locals>" not in qualname:
        return {"name": name, "target": f"{module}:{qualname}"}
    try:
        source = textwrap.dedent(inspect.getsource(tool))
    except (OSError, TypeError) as e:
        raise TypeError(
            f"tool '{name}' cannot be given to the environment: define it in a module that "
            "can be imported, or in a file its source can be read from"
        ) from e
    return {"name": name, "source": source}


def _describe(tool: Callable[..., Any]) -> str:
    try:
        # Annotations are text under `from __future__ import annotations`.
        signature = str(inspect.signature(tool)).replace("'", "")
    except (TypeError, ValueError):
        signature = "(...)"
    doc = inspect.getdoc(tool) or "No description."
    prefix = "async " if inspect.iscoroutinefunction(tool) else ""
    return f"- {prefix}{tool.__name__}{signature}: {doc}"


def _context_text(context: Sequence[Union[str, "os.PathLike[str]"]]) -> str:
    parts = []
    for entry in context:
        if isinstance(entry, os.PathLike) or (isinstance(entry, str) and os.path.isfile(entry)):
            with open(entry, encoding="utf-8") as f:
                parts.append(f.read().strip())
        else:
            parts.append(str(entry).strip())
    return "\n\n".join(parts)


class CodeEnvironment:
    """A process an agent writes code in to control the robot.

    The process joins the room as an operator. Code run in it finds
    `operator`, the robot's RPCs under `robot`, and `send_output` to return
    values. An agent gets four tools: `get_robot_schema`, `run_code`,
    `get_outputs` and `interrupt`.

    `tools` are functions the code can call by name. `context` is text, or
    paths of text files, about this robot and task; it goes into
    `get_system_prompt()`.

    WARNING: not a sandbox. The code runs with the permissions of the user
    who started it and holds an operator token for the room.
    """

    def __init__(
        self,
        *,
        tools: Sequence[Callable[..., Any]] = (),
        context: Sequence[Union[str, "os.PathLike[str]"]] = (),
        action_subscription: str = "none",
        find_timeout: float = 10.0,
    ) -> None:
        self._tools = list(tools)
        self._tool_specs = [_tool_spec(tool) for tool in self._tools]
        self._context = _context_text(context)
        self._action_subscription = action_subscription
        self._find_timeout = find_timeout
        self._process: Optional[asyncio.subprocess.Process] = None
        self._reader: Optional[asyncio.Task] = None
        self._pending: List[Output] = []
        self._images = self._chars = self._dropped = 0
        self._reading = asyncio.Lock()
        self._running = False
        self._done = asyncio.Event()
        self._robot_schema: Optional[str] = None
        self._identity: Optional[str] = None

    @property
    def identity(self) -> Optional[str]:
        """The operator's identity in the room. `None` until connected."""
        return self._identity

    async def connect(self, url: str, token: str) -> None:
        """Start the process, join the room as an operator and find the
        robot. The token needs what any operator's does."""
        if self._process is not None:
            raise RuntimeError("already connected")
        self._pending, self._images, self._chars, self._dropped = [], 0, 0, 0
        self._running = False
        process = self._process = await asyncio.create_subprocess_exec(
            sys.executable,
            "-m",
            "livekit.portal._code_worker",
            stdin=asyncio.subprocess.PIPE,
            stdout=asyncio.subprocess.PIPE,
            limit=_LINE_LIMIT,
        )
        self._send(
            {
                "url": url,
                "token": token,
                "tools": self._tool_specs,
                "action_subscription": self._action_subscription,
                "find_timeout": self._find_timeout,
            }
        )
        stdout: asyncio.StreamReader = process.stdout  # type: ignore[assignment]

        async def started() -> Dict[str, Any]:
            # A tool may print while it is imported, before `ready`.
            while line := await stdout.readline():
                message = json.loads(line)
                if message["event"] != "output":
                    return message
                self._push(Output._from_item(message["item"]))
            return {"event": "error", "message": "it exited"}

        try:
            ready = await asyncio.wait_for(started(), self._find_timeout + 30)
        except asyncio.TimeoutError:
            ready = {"event": "error", "message": "it did not start in time"}
        if ready["event"] != "ready":
            await self.disconnect()
            raise RuntimeError(f"the code environment did not start: {ready['message']}")
        self._identity, self._robot_schema = ready["identity"], ready["yaml"]
        self._reader = asyncio.ensure_future(self._read(stdout))

    async def disconnect(self) -> None:
        """Stop the process and leave the room."""
        process, self._process = self._process, None
        if process is None:
            return
        if process.stdin is not None and not process.stdin.is_closing():
            process.stdin.close()
        try:
            await asyncio.wait_for(process.wait(), 5)
        except asyncio.TimeoutError:
            process.kill()
            await process.wait()
        reader, self._reader, self._identity = self._reader, None, None
        self._robot_schema = None
        if reader is not None:
            await reader

    def _send(self, message: Dict[str, Any]) -> None:
        process, reader = self._process, self._reader
        if process is None or process.returncode is not None or (reader is not None and reader.done()):
            raise RuntimeError("the code environment is not connected")
        assert process.stdin is not None
        process.stdin.write((json.dumps(message) + "\n").encode())

    async def _read(self, stdout: asyncio.StreamReader) -> None:
        ended = "the code environment process exited"
        try:
            while line := await stdout.readline():
                message = json.loads(line)
                if message["event"] == "output":
                    self._push(Output._from_item(message["item"]))
                elif message["event"] == "robot":
                    self._robot_schema = message["yaml"]
                elif message["event"] == "done":
                    self._running = False
                    self._done.set()
        except ValueError as e:
            # One output larger than a line may be: the stream cannot be read past it,
            # and a process nothing reads must not keep running or stay in the room.
            ended = f"the code environment stopped being read: {e}"
            if self._process is not None:
                self._process.kill()
        finally:
            if self._running:
                self._pending.append(Output("error", ended))
                self._running = False
                self._done.set()

    def _push(self, output: Output) -> None:
        image = output.type == "image"
        size = 0 if image else len(str(output.value))
        over = (
            len(self._pending) >= _MAX_OUTPUTS
            or (self._images >= _MAX_IMAGES if image else self._chars + size > _MAX_TEXT_CHARS)
        )
        # An error is what ended the run: always kept.
        if over and output.type != "error":
            self._dropped += 1
            return
        self._pending.append(output)
        self._images += image
        self._chars += size

    async def _collect(self, wait_s: float) -> RunResult:
        # One reader at a time: outputs are handed out once, to whoever asked first.
        async with self._reading:
            if self._running:
                try:
                    await asyncio.wait_for(self._done.wait(), max(wait_s, 0))
                except asyncio.TimeoutError:
                    pass
            outputs, self._pending, self._images, self._chars = self._pending, [], 0, 0
            if self._dropped:
                note = (
                    f"{self._dropped} more outputs were dropped: one read returns at most {_LIMITS}. "
                    "Send less, and not on every iteration of a loop."
                )
                outputs.append(Output("text", note))
                self._dropped = 0
            return RunResult(outputs, self._running)

    def get_robot_schema(self) -> str:
        """The robot's schema as the robot wrote it: what an agent plans from."""
        if self._robot_schema is None:
            raise RuntimeError("no robot: the code environment is not connected, or the robot left")
        return self._robot_schema

    async def run_code(self, code: str, wait_s: float = 30.0) -> RunResult:
        """Run `code` and return what it pushed, once it ends or after
        `wait_s` seconds. A run that is still going is read with
        `get_outputs` or stopped with `interrupt`; until then another
        `run_code` is refused."""
        if self._running:
            refusal = "a run is still going: read it with get_outputs or stop it with interrupt"
            return RunResult([Output("error", refusal)], True)
        self._send({"op": "run", "code": code})
        self._running = True
        self._done.clear()
        return await self._collect(wait_s)

    async def get_outputs(self, wait_s: float = 30.0) -> RunResult:
        """What the current run pushed since the last read. Returns when the
        run ends or after `wait_s` seconds."""
        return await self._collect(wait_s)

    async def interrupt(self) -> RunResult:
        """Stop the current run and any task a run left going. Variables are
        kept. A motion the robot started from an RPC may continue."""
        self._send({"op": "interrupt"})
        return await self._collect(_INTERRUPT_WAIT_S)

    def get_system_prompt(self) -> str:
        """Text for any agent's system prompt: the four tools, what the
        environment holds, and how to work with a robot through it."""
        tools = "\n".join(_describe(tool) for tool in self._tools) or "None."
        prompt = SYSTEM_PROMPT.replace("{limits}", _LIMITS).replace("{tools}", tools)
        return prompt.replace("{context}", self._context or "None.")

    def get_tool_schemas(self) -> List[Dict[str, Any]]:
        """The four tools as `{name, description, parameters}` definitions,
        for any agent framework. Run one with `call_tool`."""
        return [dict(schema) for schema in TOOL_SCHEMAS]

    async def call_tool(self, name: str, arguments: Optional[Dict[str, Any]] = None) -> RunResult:
        """Run one of the four tools by name."""
        arguments = arguments or {}
        wait_s = 30.0 if arguments.get("wait_s") is None else float(arguments["wait_s"])
        if name == "get_robot_schema":
            return RunResult([Output("text", self.get_robot_schema())], self._running)
        if name == "run_code":
            return await self.run_code(arguments["code"], _RELEASE_S)
        if name == "get_outputs":
            return await self.get_outputs(wait_s)
        if name == "interrupt":
            return await self.interrupt()
        raise ValueError(f"no tool '{name}'; the tools are: {[s['name'] for s in TOOL_SCHEMAS]}")

    def get_tools(self) -> List[Any]:
        """The four tools as LiveKit Agents function tools. Each puts its
        outputs into the agent's chat as one user message, in order, images
        included, and returns how many and whether the run goes on. Needs
        `livekit-agents`."""
        try:
            from livekit.agents import RunContext, function_tool
        except ImportError as e:
            raise ImportError(
                "this builds LiveKit Agents tools: install `livekit-agents`, or use "
                "get_tool_schemas() and call_tool() with another framework"
            ) from e

        def tool(name: str) -> Any:
            async def run(raw_arguments: Dict[str, Any], context: RunContext = None) -> str:  # type: ignore[assignment]
                result = await self.call_tool(name, raw_arguments)
                if context is None:
                    return json.dumps(result.to_json())
                if name != "run_code" or not result.running:
                    return await _to_chat(result, context)
                # Free the agent; the rest of the run comes back as this tool's result.
                await context.update(f"{await _to_chat(result, context)} {_STILL_RUNNING}")
                await self._done.wait()
                return await _to_chat(await self.get_outputs(0), context)

            # Resolved types, so LiveKit Agents finds the context: this module's are strings.
            run.__annotations__ = {"raw_arguments": Dict[str, Any], "context": RunContext, "return": str}
            return run

        return [function_tool(tool(spec["name"]), raw_schema=spec) for spec in TOOL_SCHEMAS]


async def _to_chat(result: RunResult, context: Any) -> str:
    """Puts the outputs into the agent's chat as one user message, in order,
    images included: a tool's result can only be text. Returns the result."""
    from livekit.agents.llm import ImageContent

    content: List[Any] = []
    images = 0
    for output in result.outputs:
        if output.type == "image":
            images += 1
            encoded = base64.b64encode(output.data or b"").decode("ascii")
            content.append(f"image {images}: {output.name or 'frame'} ts={output.ts}")
            content.append(ImageContent(image=f"data:{output.mime};base64,{encoded}"))
        elif output.type == "json":
            content.append(json.dumps(output.value))
        else:
            content.append(f"error: {output.value}" if output.type == "error" else str(output.value))
    state = "Still running." if result.running else "Done."
    if not content:
        return f"No outputs. {state}"
    agent = context.session.current_agent
    chat = agent.chat_ctx.copy()
    chat.add_message(role="user", content=["Outputs from the code environment:", *content])
    await agent.update_chat_ctx(chat)
    count = len(result.outputs)
    return f"{count} output{'s' * (count != 1)}, in the message after this one. {state}"


def _mcp_content(result: RunResult) -> List[Dict[str, Any]]:
    content: List[Dict[str, Any]] = []
    for output in result.outputs:
        if output.type == "image":
            label = f"image {output.name or ''} ts={output.ts}".replace("  ", " ")
            content.append({"type": "text", "text": label})
            content.append({"type": "image", "data": output.to_json()["data"], "mimeType": output.mime})
        elif output.type == "json":
            content.append({"type": "text", "text": json.dumps(output.value)})
        else:
            prefix = "error: " if output.type == "error" else ""
            content.append({"type": "text", "text": f"{prefix}{output.value}"})
    if result.running:
        content.append({"type": "text", "text": "(still running: call get_outputs or interrupt)"})
    return content or [{"type": "text", "text": "(no output)"}]


async def serve_mcp(env: CodeEnvironment, stdin: Any = None, stdout: Any = None) -> None:
    """Serve a connected environment's four tools over MCP, on stdio."""
    stdin, stdout = stdin or sys.stdin, stdout or sys.stdout
    loop = asyncio.get_running_loop()

    def reply(message_id: Any, result: Any = None, error: Optional[Dict[str, Any]] = None) -> None:
        body = {"result": result} if error is None else {"error": error}
        stdout.write(json.dumps({"jsonrpc": "2.0", "id": message_id, **body}) + "\n")
        stdout.flush()

    async def call(message_id: Any, params: Dict[str, Any]) -> None:
        try:
            result = await env.call_tool(params.get("name", ""), params.get("arguments"))
            failed = any(output.type == "error" for output in result.outputs)
            reply(message_id, {"content": _mcp_content(result), "isError": failed})
        except Exception as e:  # noqa: BLE001
            text = f"{type(e).__name__}: {e}"
            reply(message_id, {"content": [{"type": "text", "text": text}], "isError": True})

    calls = set()
    while line := await loop.run_in_executor(None, stdin.readline):
        if not line.strip():
            continue
        try:
            message = json.loads(line)
        except ValueError:
            reply(None, error={"code": -32700, "message": "parse error"})
            continue
        if not isinstance(message, dict):
            reply(None, error={"code": -32600, "message": "invalid request"})
            continue
        method, message_id = message.get("method"), message.get("id")
        params = message.get("params") or {}
        if message_id is None:
            continue
        if method == "initialize":
            requested = params.get("protocolVersion", "2025-06-18")
            reply(
                message_id,
                {
                    "protocolVersion": requested,
                    "capabilities": {"tools": {}},
                    "serverInfo": {"name": "livekit-portal-code-environment", "version": "0.4"},
                    "instructions": env.get_system_prompt(),
                },
            )
        elif method == "ping":
            reply(message_id, {})
        elif method == "tools/list":
            tools = [
                {"name": s["name"], "description": s["description"], "inputSchema": s["parameters"]}
                for s in TOOL_SCHEMAS
            ]
            reply(message_id, {"tools": tools})
        elif method == "tools/call":
            # Not awaited here, so `interrupt` is read while `run_code` waits.
            task = asyncio.ensure_future(call(message_id, params))
            calls.add(task)
            task.add_done_callback(calls.discard)
        else:
            reply(message_id, error={"code": -32601, "message": f"method not found: {method}"})
    await asyncio.gather(*calls)


def add_parser(subparsers: Any) -> None:
    parser = subparsers.add_parser(
        "code-env",
        help="serve a code environment for an agent over MCP",
        description="Join a room as an operator and serve the code environment's tools "
        "(get_robot_schema, run_code, get_outputs, interrupt) over MCP on stdio. "
        "Not a sandbox: the agent's code runs with your permissions.",
    )
    parser.add_argument("--url", default=os.environ.get("LIVEKIT_URL"), help="default: $LIVEKIT_URL")
    parser.add_argument("--token", default=os.environ.get("LIVEKIT_TOKEN"),
                        help="an operator's token for the room; default: $LIVEKIT_TOKEN")
    parser.add_argument("--context", action="append", default=[],
                        help="a text file, or text, added to the agent's instructions; repeatable")
    parser.add_argument("--tool", action="append", default=[],
                        help="a function the code can call, as module:function; repeatable")
    parser.set_defaults(run=_run)


def _run(args: Any) -> int:
    if not args.url or not args.token:
        print("code-env needs --url and --token, or LIVEKIT_URL and LIVEKIT_TOKEN", file=sys.stderr)
        return 2

    async def serve() -> None:
        env = CodeEnvironment(tools=[pkgutil.resolve_name(spec) for spec in args.tool], context=args.context)
        await env.connect(args.url, args.token)
        try:
            await serve_mcp(env)
        finally:
            await env.disconnect()

    asyncio.run(serve())
    return 0
