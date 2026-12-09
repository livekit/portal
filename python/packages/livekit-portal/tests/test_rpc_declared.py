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

"""RPCs declared in code, without a room: the schema built from type hints,
the checking of a call's arguments, and the reply."""

import asyncio
import json
import threading
from dataclasses import dataclass
from typing import Annotated, Any, Dict, List, Literal, Optional, TypedDict

import numpy as np
import pytest

from livekit.portal import (
    Operator,
    Robot,
    RobotSchema,
    RpcError,
    RpcInvocationData,
    _Dispatcher,
    _RpcHandlerAdapter,
)
from livekit.portal import livekit_portal_ffi as ffi
from livekit.portal._rpc import Declared

ROBOT = {"version": 2, "state": [{"name": "j", "dtype": "f32"}]}


class Limits(TypedDict):
    low: Annotated[float, "rad"]
    high: float


@dataclass
class Pose:
    x: float
    y: float
    yaw: Annotated[float, "rad"] = 0.0
    limits: Optional[Limits] = None


class Frame:
    """Not something an RPC can take."""

    def __init__(self, pixels: np.ndarray) -> None:
        self.pixels = pixels


@dataclass
class Image:
    pixels: np.ndarray


def _params(fn: Any) -> Dict[str, Any]:
    return Declared.from_function(fn, None, None).params


def _one(hint: Any) -> Dict[str, Any]:
    """The schema of one required parameter `v` typed `hint`."""

    def f(v):  # noqa: ANN001
        pass

    f.__annotations__ = {"v": hint}
    return _params(f)["properties"]["v"]


# --- type hints to schema ----------------------------------------------------


def test_a_scalar_hint():
    scalars = {bool: "boolean", int: "integer", float: "number", str: "string"}
    assert {hint: _one(hint) for hint in scalars} == {h: {"type": t} for h, t in scalars.items()}


def test_a_list_hint():
    assert _one(list[int]) == {"type": "array", "items": {"type": "integer"}}
    assert _one(List[Optional[str]]) == {
        "type": "array",
        "items": {"anyOf": [{"type": "string"}, {"type": "null"}]},
    }
    assert _one(list) == {"type": "array"}


def test_a_dict_hint():
    assert _one(dict) == {"type": "object"}
    assert _one(Dict[str, float]) == {"type": "object", "additionalProperties": {"type": "number"}}


def test_an_optional_hint():
    assert _one(Optional[float]) == {"anyOf": [{"type": "number"}, {"type": "null"}]}
    assert _one(int | None) == {"anyOf": [{"type": "integer"}, {"type": "null"}]}
    assert _one(Optional[list[bool]]) == {
        "anyOf": [{"type": "array", "items": {"type": "boolean"}}, {"type": "null"}]
    }


def test_a_literal_hint():
    assert _one(Literal["slow", "fast"]) == {"type": "string", "enum": ["slow", "fast"]}
    assert _one(Literal[1, 2]) == {"type": "integer", "enum": [1, 2]}
    assert _one(Literal["off", 0]) == {"enum": ["off", 0]}


POSE = {
    "type": "object",
    "properties": {
        "x": {"type": "number"},
        "y": {"type": "number"},
        "yaw": {"type": "number", "description": "rad", "default": 0.0},
        "limits": {
            "anyOf": [
                {
                    "type": "object",
                    "properties": {
                        "low": {"type": "number", "description": "rad"},
                        "high": {"type": "number"},
                    },
                    "required": ["low", "high"],
                },
                {"type": "null"},
            ],
            "default": None,
        },
    },
    "required": ["x", "y"],
}


def test_a_dataclass_with_a_typeddict_inside():
    async def follow(path: list[Pose], speed: Annotated[float, "m/s"] = 0.1) -> int:
        """Drive through each pose in turn.

        Returns the number reached."""

    declared = Declared.from_function(follow, None, None)
    assert declared.name == "follow"
    assert declared.description == "Drive through each pose in turn.\n\nReturns the number reached."
    assert declared.params == {
        "type": "object",
        "properties": {
            "path": {"type": "array", "items": POSE},
            "speed": {"type": "number", "description": "m/s", "default": 0.1},
        },
        "required": ["path"],
    }


def test_the_call_parameter_is_not_in_the_schema():
    def stop(call: RpcInvocationData) -> None:
        """Stop now."""

    def note(text: str, call: Annotated[RpcInvocationData, "the call"]) -> None:
        pass

    assert _params(stop) == {"type": "object", "properties": {}}
    assert _params(note) == {"type": "object", "properties": {"text": {"type": "string"}}, "required": ["text"]}


def test_a_name_and_description_given_replace_the_functions():
    def f() -> None:
        """Docstring."""

    declared = Declared.from_function(f, "go", "Go somewhere.")
    assert (declared.name, declared.description) == ("go", "Go somewhere.")
    assert Declared.from_function(lambda: None, None, None).description == ""


@pytest.mark.parametrize(
    "source, error",
    [
        ("def move_to(*points: float): pass", "move_to: `*points` cannot be an RPC parameter"),
        ("def move_to(x: float, **extra: float): pass", "move_to: `**extra` cannot be an RPC parameter"),
        ("def move_to(x, y: float): pass", "move_to: parameter `x` has no type hint"),
        ("def move_to(x: float, /): pass", "move_to: parameter `x` is positional-only"),
        ("def move_to(frame: Frame): pass", "move_to: parameter `frame` has a type an RPC cannot take: Frame"),
        ("def move_to(image: Image): pass", "move_to: parameter `image` has a type an RPC cannot take: ndarray"),
        ("def move_to(x: int | str): pass", "move_to: parameter `x` has a type an RPC cannot take"),
        ("def move_to(x: Dict[int, str]): pass", "move_to: parameter `x` has a type an RPC cannot take"),
        ("def move_to(x: float = float('nan')): pass", "the default of `x` cannot be written as JSON"),
    ],
    ids=["args", "kwargs", "no-hint", "positional-only", "class", "dataclass-field", "union", "int-keys", "default"],
)
def test_a_function_an_rpc_cannot_be_is_refused_when_declared(source, error):
    namespace = {**globals()}
    exec(source, namespace)
    with pytest.raises(TypeError, match=error.replace("*", r"\*")):
        Robot(ROBOT).rpc(namespace["move_to"])


def test_the_decorator_takes_options_and_returns_the_function():
    robot = Robot(ROBOT)

    @robot.rpc
    def home() -> str:
        """Go home."""
        return "home"

    @robot.rpc(name="drive", timeout=2.5)
    async def follow(path: list[Pose]) -> int:
        return len(path)

    @robot.rpc(hidden=True)
    def reset() -> None:
        pass

    assert home() == "home"
    assert asyncio.run(follow([])) == 0
    rpcs = robot.get_schema().rpcs
    assert list(rpcs) == ["home", "drive"]
    assert (rpcs["home"].timeout, rpcs["drive"].timeout) == (10, 2.5)
    *listed, hidden = robot.get_rpcs()
    assert listed == list(rpcs.values())
    assert (hidden.name, hidden.hidden) == ("reset", True)
    assert rpcs["drive"].params == {"type": "object", "properties": {"path": {"type": "array", "items": POSE}}, "required": ["path"]}


def test_the_stored_schema_is_the_written_one_with_the_rpcs():
    written = "version: 2\n# the arm\nstate:\n  - { name: j, dtype: f32 }  # rad"
    robot = Robot(written)

    @robot.rpc
    def home() -> None:
        """Go home."""

    raw = robot.get_raw_schema()
    assert raw.startswith(written + "\n\n# Added by Portal from the robot's code.\nrpcs:\n  - {")
    assert RobotSchema.parse(raw) == robot.get_schema()

    # A dict is written so the block can follow it.
    robot = Robot(ROBOT)
    robot.rpc(home)
    assert RobotSchema.parse(robot.get_raw_schema()).rpcs["home"].description == "Go home."


def test_an_operators_schema_is_its_meta_and_its_rpcs():
    p = Operator(meta={"description": "Pi0 policy"})
    assert p.get_raw_schema() == '# Written by Portal\nversion: 2\nmeta: {"description":"Pi0 policy"}\n'
    assert p.get_rpcs() == []

    @p.rpc
    def run_task(prompt: str) -> str:
        """Run the policy on a task."""
        return prompt

    assert p.get_raw_schema().startswith('# Written by Portal\nversion: 2\nmeta: {"description":"Pi0 policy"}\nrpcs:\n  - {')
    assert p.get_schema().meta == {"description": "Pi0 policy"}
    assert p.get_schema().rpcs["run_task"].description == "Run the policy on a task."
    assert p.get_rpcs() == [p.get_schema().rpcs["run_task"]]


# --- a call: arguments and reply ---------------------------------------------


def _call(fn: Any, payload: str, *, caller: str = "op") -> str:
    """The reply the handler sends, or the RpcError it answers with."""
    declared = Declared.from_function(fn, None, None)
    data = ffi.RpcInvocationData(request_id="r", caller_identity=caller, payload=payload, response_timeout_ms=1500)

    async def handle() -> str:
        dispatcher = _Dispatcher()
        dispatcher.loop = asyncio.get_running_loop()
        return await _RpcHandlerAdapter(declared, dispatcher).handle(data)

    return asyncio.run(handle())


def _refused(fn: Any, payload: str) -> str:
    with pytest.raises(ffi.RpcError.Error) as raised:
        _call(fn, payload)
    assert raised.value.code == 1500
    return raised.value.message


def move_to(x: float, y: float, speed: Annotated[float, "m/s"] = 0.1) -> Dict[str, float]:
    return {"x": x, "y": y, "speed": speed}


def count(n: int) -> int:
    return n


def toggle(on: bool) -> bool:
    return on


def maybe(v: Optional[float]) -> Optional[float]:
    return v


def follow(path: list[Pose]) -> List[Pose]:
    return path


def test_arguments_arrive_as_keywords_with_their_types():
    assert json.loads(_call(move_to, '{"x": 1, "y": 2.5}')) == {"x": 1.0, "y": 2.5, "speed": 0.1}
    assert json.loads(_call(count, '{"n": 3}')) == 3
    assert json.loads(_call(count, '{"n": 3.0}')) == 3, "JSON has one number type"
    poses = json.loads(_call(follow, '{"path": [{"x": 1, "y": 2, "limits": {"low": -1, "high": 1}}]}'))
    assert poses == [{"x": 1.0, "y": 2.0, "yaw": 0.0, "limits": {"low": -1, "high": 1}}]


def test_dataclass_arguments_are_built():
    seen = []

    def drive(path: list[Pose], call: RpcInvocationData) -> None:
        seen.append((path, call.caller_identity, call.response_timeout))

    assert _call(drive, '{"path": [{"x": 1, "y": 2}]}') == "null"
    assert seen == [([Pose(1.0, 2.0)], "op", 1.5)]
    assert type(seen[0][0][0].x) is float


@pytest.mark.parametrize(
    "fn, payload, error",
    [
        (move_to, '{"x": 1}', "`y` is missing"),
        (move_to, '{"x": 1, "y": 2, "z": 3}', "`z` is not a parameter; it takes x, y, speed"),
        (move_to, '{"x": true, "y": 2}', "`x` must be a number"),
        (follow, '{"path": [{"x": 1, "y": 2}, {"x": 1, "y": "up"}]}', "`path[1].y` must be a number"),
        (follow, '{"path": [{"x": 1, "y": 2, "limits": {"low": 0}}]}', "`path[0].limits.high` is missing"),
        (follow, '{"path": {"x": 1}}', "`path` must be a list"),
        (count, '{"n": 1.5}', "`n` must be an integer"),
        (toggle, '{"on": 1}', "`on` must be a boolean"),
        (move_to, "{x: 1}", "the payload is not JSON"),
        (move_to, "[1, 2]", "the payload must be a JSON object of the arguments"),
    ],
    ids=[
        "missing", "unknown", "wrong-type", "nested-wrong-type", "typeddict-missing", "not-a-list",
        "fraction-for-int", "int-for-bool", "not-json", "not-an-object",
    ],
)
def test_bad_arguments_are_answered_with_what_is_wrong(fn, payload, error):
    message = _refused(fn, payload)
    assert message.startswith(f"invalid arguments for {fn.__name__}: ")
    assert error in message


def test_null_is_an_optional_argument():
    assert _call(maybe, '{"v": null}') == "null"
    assert _call(maybe, '{"v": 2}') == "2.0"
    assert "`v` is missing" in _refused(maybe, "{}")


def test_an_empty_payload_is_no_arguments():
    def stop() -> str:
        return "stopped"

    assert _call(stop, "") == '"stopped"'
    assert "`x` is missing" in _refused(move_to, "")


@pytest.mark.parametrize(
    "value, reply",
    [
        ({"a": [1, 2], "b": None}, '{"a": [1, 2], "b": null}'),
        ([Pose(1, 2)], '[{"x": 1, "y": 2, "yaw": 0.0, "limits": null}]'),
        (np.float32(0.5), "0.5"),
        (np.array([[1.5], [2.5]], dtype=np.float32), "[[1.5], [2.5]]"),
    ],
    ids=["json", "dataclasses", "np-scalar", "np-array"],
)
def test_the_return_value_is_sent_as_json(value, reply):
    async def answer() -> Any:
        return value

    assert _call(answer, "{}") == reply


@pytest.mark.parametrize("value", [object(), float("nan")], ids=["not-encodable", "nan"])
def test_a_reply_json_cannot_hold_is_an_error(value):
    def answer() -> Any:
        return value

    assert "answer returned a value JSON cannot hold" in _refused(answer, "{}")


def test_raised_errors_reach_the_caller():
    def refuse() -> None:
        raise RpcError(4001, "arm is not homed", "retry")

    def crash() -> None:
        raise ZeroDivisionError("oops")

    with pytest.raises(ffi.RpcError.Error) as raised:
        _call(refuse, "")
    assert (raised.value.code, raised.value.message, raised.value.data) == (4001, "arm is not homed", "retry")
    assert _refused(crash, "") == "handler raised ZeroDivisionError: oops"


def test_a_handler_runs_on_its_peers_loop():
    """UniFFI calls every handler on one loop; each peer's runs on its own."""
    peer_loop = asyncio.new_event_loop()
    thread = threading.Thread(target=peer_loop.run_forever)
    thread.start()
    ran_on = []

    async def where() -> None:
        ran_on.append(asyncio.get_running_loop())

    dispatcher = _Dispatcher()
    dispatcher.loop = peer_loop
    data = ffi.RpcInvocationData(request_id="r", caller_identity="op", payload="", response_timeout_ms=1000)
    try:
        asyncio.run(_RpcHandlerAdapter(Declared.from_function(where, None, None), dispatcher).handle(data))
    finally:
        peer_loop.call_soon_threadsafe(peer_loop.stop)
        thread.join()
        peer_loop.close()
    assert ran_on == [peer_loop]
