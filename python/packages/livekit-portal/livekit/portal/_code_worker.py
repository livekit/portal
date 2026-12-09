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

"""The process a `CodeEnvironment` starts: an operator in the room, and the
namespace an agent's code runs in. It talks to its parent in JSON lines, on
stdin and on what was stdout."""

from __future__ import annotations

import ast
import asyncio
import base64
import contextvars
import dataclasses
import inspect
import io
import json
import linecache
import os
import pkgutil
import signal
import struct
import sys
import threading
import traceback
import weakref
import zlib
from collections.abc import Mapping
from typing import Any, Callable, Dict, Iterator, List, Optional

# WARNING: this process runs code a model wrote, with the permissions of the
# user who started it. It is not a sandbox.


class _Interrupted(BaseException):
    """Raised inside a run to stop it. Not `KeyboardInterrupt`: asyncio
    re-raises that one out of the event loop."""


# Set inside a run, so every task the run starts, and every task those start, carries it.
_IN_RUN = contextvars.ContextVar("in_run", default=False)


def _png(rgb: bytes, width: int, height: int) -> bytes:
    def chunk(kind: bytes, body: bytes) -> bytes:
        return struct.pack(">I", len(body)) + kind + body + struct.pack(">I", zlib.crc32(kind + body))

    stride = width * 3
    rows = b"".join(b"\x00" + rgb[y * stride : (y + 1) * stride] for y in range(height))
    header = struct.pack(">IIBBBBB", width, height, 8, 2, 0, 0, 0)
    return (
        b"\x89PNG\r\n\x1a\n"
        + chunk(b"IHDR", header)
        + chunk(b"IDAT", zlib.compress(rows, 6))
        + chunk(b"IEND", b"")
    )


def _image_item(rgb: bytes, width: int, height: int, name: Optional[str], ts: Optional[int]) -> dict:
    try:
        from PIL import Image
    except ImportError:
        mime, data = "image/png", _png(rgb, width, height)
    else:
        buffer = io.BytesIO()
        Image.frombytes("RGB", (width, height), rgb).save(buffer, format="JPEG", quality=80)
        mime, data = "image/jpeg", buffer.getvalue()
    return {"type": "image", "name": name, "ts": ts, "mime": mime, "data": base64.b64encode(data).decode("ascii")}


def _plain(value: Any) -> Any:
    """`value` as something `json.dumps` takes."""
    if dataclasses.is_dataclass(value) and not isinstance(value, type):
        return {f.name: _plain(getattr(value, f.name)) for f in dataclasses.fields(value)}
    if isinstance(value, Mapping):
        return {str(k): _plain(v) for k, v in value.items()}
    if isinstance(value, (list, tuple, set, frozenset)):
        return [_plain(v) for v in value]
    if isinstance(value, (str, int, float, bool)) or value is None:
        return value
    if hasattr(value, "tolist"):
        return value.tolist()
    if hasattr(value, "name") and hasattr(value, "value"):
        return str(value.name).lower()
    return repr(value)


def to_items(value: Any, name: Optional[str] = None) -> List[dict]:
    """What `send_output(value)` pushes."""
    from . import GroupSample, Observation, Participant, RobotParticipant, VideoFrameData

    if isinstance(value, str):
        return [{"type": "text", "value": value}]
    if isinstance(value, Participant):
        described = {"identity": value.identity, "role": _plain(value.role), "schema": _plain(value.get_schema())}
        return [{"type": "json", "value": described}]
    if isinstance(value, RobotParticipant):
        return [{"type": "json", "value": {"identity": value.identity, "schema": _plain(value.get_schema())}}]
    if isinstance(value, VideoFrameData):
        return [_image_item(value.data, value.width, value.height, name, value.timestamp_us)]
    if isinstance(value, Observation):
        groups = {group: dict(sample.values) for group, sample in value.groups.items()}
        doc = {"view": value.view, "ts": value.timestamp_us, "groups": groups}
        frames = [item for camera, frame in value.frames.items() for item in to_items(frame, camera)]
        return [{"type": "json", "value": doc}, *frames]
    if isinstance(value, GroupSample):
        return [{"type": "json", "value": dict(value.values)}]
    shape = getattr(value, "shape", None)
    if shape is not None and len(shape) == 3 and shape[2] == 3 and str(value.dtype) == "uint8":
        return [_image_item(value.tobytes(), shape[1], shape[0], name, None)]
    return [{"type": "json", "value": _plain(value)}]


def _signature(parameters: Dict[str, Any]) -> inspect.Signature:
    required = set(parameters.get("required", []))
    params = [
        inspect.Parameter(
            arg,
            inspect.Parameter.KEYWORD_ONLY,
            default=inspect.Parameter.empty if arg in required else None,
        )
        for arg in parameters.get("properties", {})
        if arg.isidentifier()
    ]
    return inspect.Signature(params)


def _rpc_function(participant: Any, spec: Dict[str, Any]) -> Callable[..., Any]:
    name, parameters = spec["name"], spec.get("parameters") or {}
    required = list(parameters.get("required", []))
    identity = participant.identity

    async def call(**kwargs: Any) -> Any:
        missing = [arg for arg in required if arg not in kwargs]
        if missing:
            raise TypeError(f"{name}() missing required argument {missing[0]!r}")
        return await participant.call(name, **kwargs)

    call.__name__ = call.__qualname__ = name
    described = spec.get("description") or "No description."
    properties = parameters.get("properties")
    schema = f"\n\nArguments (JSON Schema):\n{json.dumps(properties, indent=2)}" if properties else ""
    call.__doc__ = f"{described}{schema}\n\nCalls the RPC on '{identity}' and returns its reply, parsed from JSON."
    call.__signature__ = _signature(parameters)  # type: ignore[attr-defined]
    return call


class Rpcs:
    """One async method per RPC a participant declares: `await x.name(arg=1)`.
    A name that is not a Python identifier is reached as `x["name"]`."""

    def __init__(self, label: str, find: Callable[[], Any]) -> None:
        self._label = label
        self._find = find

    def _specs(self) -> tuple[Any, List[Dict[str, Any]]]:
        participant = self._find()
        if participant is None:
            raise RuntimeError(f"{self._label} is not in the room")
        return participant, participant.get_rpc_tool_schemas()

    def __getitem__(self, name: str) -> Callable[..., Any]:
        participant, specs = self._specs()
        for spec in specs:
            if spec["name"] == name:
                return _rpc_function(participant, spec)
        declared = ", ".join(spec["name"] for spec in specs) or "none"
        raise AttributeError(f"{self._label} declares no RPC {name!r}; it declares: {declared}")

    def __getattr__(self, name: str) -> Callable[..., Any]:
        if name.startswith("_"):
            raise AttributeError(name)
        return self[name]

    def __dir__(self) -> List[str]:
        return [spec["name"] for spec in self._specs()[1]]

    def __repr__(self) -> str:
        try:
            return f"<RPCs of {self._label}: {', '.join(dir(self)) or 'none'}>"
        except RuntimeError as e:
            return f"<{e}>"


class Operators(Mapping):
    """The other operators in the room now, by identity."""

    def __init__(self, operator: Any) -> None:
        self._operator = operator

    def _list(self) -> List[Any]:
        from . import Role

        return [p for p in self._operator.get_participants() if p.role == Role.OPERATOR]

    def _find(self, identity: str) -> Any:
        return next((p for p in self._list() if p.identity == identity), None)

    def __getitem__(self, identity: str) -> Rpcs:
        if self._find(identity) is None:
            present = ", ".join(p.identity for p in self._list()) or "none"
            raise KeyError(f"no operator {identity!r} in the room; present: {present}")
        label = f"operator '{identity}'"
        return Rpcs(label, lambda: self._find(identity))

    def __iter__(self) -> Iterator[str]:
        return iter([p.identity for p in self._list()])

    def __len__(self) -> int:
        return len(self._list())

    def __repr__(self) -> str:
        return f"<operators: {', '.join(self) or 'none'}>"


def _load_tool(tool: Dict[str, str], namespace: Dict[str, Any]) -> None:
    if "source" in tool:
        exec(compile(tool["source"], f"<tool {tool['name']}>", "exec"), namespace)
    else:
        namespace[tool["name"]] = pkgutil.resolve_name(tool["target"])


class _Stdout(io.TextIOBase):
    """`print` pushes one text output per line."""

    def __init__(self, push: Callable[[dict], None]) -> None:
        self._push = push
        self._partial = ""

    def writable(self) -> bool:
        return True

    def write(self, text: str) -> int:
        *lines, self._partial = (self._partial + text).split("\n")
        for line in lines:
            self._push({"type": "text", "value": line})
        return len(text)

    def end_run(self) -> None:
        if self._partial:
            self._push({"type": "text", "value": self._partial})
            self._partial = ""


class Worker:
    def __init__(self) -> None:
        # The parent reads what was stdout. Anything else that writes to fd 1,
        # native code included, goes to stderr instead.
        self._channel = os.fdopen(os.dup(1), "w", encoding="utf-8")
        os.dup2(2, 1)
        # The parent writes to what was stdin. Code that reads stdin gets
        # nothing, not the parent's next message.
        self.inbox = os.fdopen(os.dup(0), "r", encoding="utf-8")
        sys.stdin = open(os.devnull, encoding="utf-8")
        os.dup2(sys.stdin.fileno(), 0)
        self._lock = threading.Lock()
        self._stdout = _Stdout(self._output)
        sys.stdout = self._stdout  # type: ignore[assignment]
        self._run: Optional[asyncio.Task] = None
        # What runs left going: interrupted with the run.
        self._spawned: "weakref.WeakSet[asyncio.Task]" = weakref.WeakSet()
        self._runs = 0
        self.namespace: Dict[str, Any] = {}
        self.operator: Any = None

    def send(self, message: dict) -> None:
        with self._lock:
            self._channel.write(json.dumps(message) + "\n")
            self._channel.flush()

    def _output(self, item: dict) -> None:
        self.send({"event": "output", "item": item})

    def send_output(self, value: Any, name: Optional[str] = None) -> None:
        """Push `value` into the outputs the agent gets back. Text, numbers,
        dicts, camera frames and observations are accepted; a camera frame
        arrives as an image. `name` labels a frame."""
        self._stdout.end_run()
        for item in to_items(value, name):
            self._output(item)

    async def start(self, config: dict) -> None:
        from . import Operator

        key = config["e2ee_key"]
        operator = self.operator = Operator(
            action_subscription=config["action_subscription"],
            e2ee_key=None if key is None else base64.b64decode(key),
            time_sync_source=config["time_sync_source"],
        )
        await operator.connect(config["url"], config["token"])
        robot = await operator.find_robot_participant(timeout=config["find_timeout"])
        operator.on_robot_changed(
            lambda changed: self.send(
                {"event": "robot", "yaml": None if changed is None else changed.get_raw_schema()}
            )
        )
        self.namespace.update(
            __name__="__portal__",
            asyncio=asyncio,
            operator=operator,
            robot=Rpcs("the robot", operator.get_robot_participant),
            operators=Operators(operator),
            send_output=self.send_output,
        )
        for tool in config["tools"]:
            _load_tool(tool, self.namespace)
        self.send({"event": "ready", "identity": operator.identity, "yaml": robot.get_raw_schema()})

    def task_factory(self, loop: asyncio.AbstractEventLoop, coro: Any, **kwargs: Any) -> asyncio.Task:
        task = asyncio.Task(coro, loop=loop, **kwargs)
        context = kwargs.get("context")
        if context.get(_IN_RUN, False) if context is not None else _IN_RUN.get():
            self._spawned.add(task)
        return task

    def _interruptible(self) -> List[asyncio.Task]:
        return [task for task in (self._run, *self._spawned) if task is not None and not task.done()]

    def on_sigint(self, _signum: int, _frame: Any) -> None:
        try:
            current = asyncio.current_task()
        except RuntimeError:
            return
        # Only code a run started is interrupted, never the event loop.
        if current is not None and current in self._interruptible():
            raise _Interrupted

    def interrupt(self, loop: asyncio.AbstractEventLoop) -> None:
        """From another thread. Cancelling stops a task that is awaiting; the
        signal stops one that is busy or blocked outside the event loop."""

        def cancel() -> None:
            for task in self._interruptible():
                task.cancel()

        loop.call_soon_threadsafe(cancel)
        signal.pthread_kill(threading.main_thread().ident, signal.SIGINT)

    async def run(self, code: str) -> None:
        self._run = asyncio.ensure_future(self._execute(code))
        try:
            await self._run
        except BaseException:  # noqa: BLE001
            # Whatever ended the run was reported by `_execute`.
            pass
        finally:
            self._run = None
            self.send({"event": "done"})

    async def _execute(self, code: str) -> None:
        _IN_RUN.set(True)
        self._runs += 1
        filename = f"<run {self._runs}>"
        linecache.cache[filename] = (len(code), None, code.splitlines(True), filename)
        try:
            compiled = compile(code, filename, "exec", flags=ast.PyCF_ALLOW_TOP_LEVEL_AWAIT)
            result = eval(compiled, self.namespace)
            if inspect.isawaitable(result):
                await result
        except BaseException as e:  # noqa: BLE001
            text = "interrupted"
            if not isinstance(e, (asyncio.CancelledError, _Interrupted)):
                trace = e.__traceback__
                # Drop this file's own frames from the top.
                while trace is not None and trace.tb_frame.f_code.co_filename == __file__:
                    trace = trace.tb_next
                text = "".join(traceback.format_exception(type(e), e, trace)).rstrip()
            self._stdout.end_run()
            self._output({"type": "error", "value": text})
        finally:
            self._stdout.end_run()


async def _main(worker: Worker) -> None:
    loop = asyncio.get_running_loop()
    loop.set_task_factory(worker.task_factory)
    try:
        await worker.start(json.loads(worker.inbox.readline()))
    except BaseException as e:  # noqa: BLE001
        worker.send({"event": "error", "message": f"{type(e).__name__}: {e}"})
        return

    inbox: asyncio.Queue = asyncio.Queue()

    def read() -> None:
        for line in worker.inbox:
            message = json.loads(line)
            if message["op"] == "interrupt":
                worker.interrupt(loop)
            else:
                loop.call_soon_threadsafe(inbox.put_nowait, message)
        # The parent is gone: nothing may keep driving the robot.
        loop.call_soon_threadsafe(inbox.put_nowait, {"op": "stop"})
        worker.interrupt(loop)

    threading.Thread(target=read, daemon=True).start()
    while True:
        message = await inbox.get()
        if message["op"] == "stop":
            break
        await worker.run(message["code"])
    await worker.operator.disconnect()


def main() -> None:
    worker = Worker()
    signal.signal(signal.SIGINT, worker.on_sigint)
    asyncio.run(_main(worker))


if __name__ == "__main__":
    main()
