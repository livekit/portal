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
from dataclasses import dataclass, field
from typing import Annotated, Any, Dict, List, Literal, Optional, TypedDict

import numpy as np
import pytest

from livekit.portal import (
    Observer,
    Operator,
    PortalError,
    Robot,
    RobotParticipant,
    RobotSchema,
    RpcError,
    RpcInvocationData,
    _RpcHandlerAdapter,
)
from livekit.portal import livekit_portal_ffi as ffi
from livekit.portal._rpc import Declared

ROBOT = {"version": 2, "role": "robot", "state": [{"name": "j", "dtype": "f32"}]}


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


@pytest.mark.parametrize(
    "hint, schema",
    [
        (bool, {"type": "boolean"}),
        (int, {"type": "integer"}),
        (float, {"type": "number"}),
        (str, {"type": "string"}),
    ],
    ids=["bool", "int", "float", "str"],
)
def test_a_scalar_hint(hint, schema):
    assert _one(hint) == schema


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
        ("def move_to(frames: list[Frame]): pass", "move_to: parameter `frames` has a type an RPC cannot take: Frame"),
        ("def move_to(image: Image): pass", "move_to: parameter `image` has a type an RPC cannot take: ndarray"),
        ("def move_to(x: int | str): pass", "move_to: parameter `x` has a type an RPC cannot take"),
        ("def move_to(x: Any): pass", "move_to: parameter `x` has a type an RPC cannot take: Any"),
        ("def move_to(x: Dict[int, str]): pass", "move_to: parameter `x` has a type an RPC cannot take"),
        ("def move_to(x: tuple[int, int]): pass", "move_to: parameter `x` has a type an RPC cannot take"),
        ("def move_to(x: float = float('nan')): pass", "the default of `x` cannot be written as JSON"),
    ],
    ids=["args", "kwargs", "no-hint", "positional-only", "class", "nested-class", "dataclass-field", "union", "any", "int-keys", "tuple", "default"],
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

    @robot.rpc(name="drive", timeout=2.5, active_operator_only=True)
    async def follow(path: list[Pose]) -> int:
        return len(path)

    assert home() == "home"
    assert asyncio.run(follow([])) == 0
    rpcs = robot.get_schema().rpcs
    assert list(rpcs) == ["home", "drive"]
    assert (rpcs["home"].timeout, rpcs["home"].active_operator_only) == (10, False)
    assert (rpcs["drive"].timeout, rpcs["drive"].active_operator_only) == (2.5, True)
    assert rpcs["drive"].params == {"type": "object", "properties": {"path": {"type": "array", "items": POSE}}, "required": ["path"]}


def test_the_stored_schema_is_the_written_one_with_the_rpcs():
    written = "version: 2\nrole: robot\n# the arm\nstate:\n  - { name: j, dtype: f32 }  # rad"
    robot = Robot(written)

    @robot.rpc
    def home() -> None:
        """Go home."""

    raw = robot.get_raw_schema()
    assert raw.startswith(written + "\n\n# Added by Portal from the robot's code.\nrpcs:\n  - {")
    assert RobotSchema.parse(raw) == robot.get_schema()
    assert ffi.schema_name(raw) != ffi.schema_name(written)

    # A dict is written so the block can follow it.
    robot = Robot(ROBOT)
    robot.rpc(home)
    assert RobotSchema.parse(robot.get_raw_schema()).rpcs["home"].description == "Go home."


@pytest.mark.parametrize("peer", [Operator, Observer])
def test_an_operator_with_rpcs_and_no_schema_gets_one(peer):
    p = peer()
    assert (p.get_schema(), p.get_raw_schema()) == (None, None)

    @p.rpc
    def run_task(prompt: str) -> str:
        """Run the policy on a task."""
        return prompt

    role = peer.__name__.lower()
    assert p.get_raw_schema().startswith(f"version: 2\nrole: {role}\n\n# Added by Portal from the {role}'s code.\n")
    assert p.get_schema().rpcs["run_task"].description == "Run the policy on a task."


def test_rpcs_in_the_yaml_are_refused():
    message = "`rpcs` is not a schema section: declare RPCs in code"
    with pytest.raises(PortalError.Schema, match=message):
        Robot({**ROBOT, "rpcs": [{"name": "home"}]})
    with pytest.raises(PortalError.Schema, match=message):
        Operator(schema="version: 2\nrole: operator\nrpcs: []\n")
    with pytest.raises(PortalError.Schema, match=message):
        Observer(schema={"version": 2, "role": "observer", "rpcs": []})


@pytest.mark.parametrize("bad", ["", "x" * 65, "arm.move_to", "move to", "bewegung_ü"])
def test_rpc_names_are_tool_names(bad):
    with pytest.raises(PortalError.InvalidRpc, match=f"RPC name `{bad}`: use letters, digits, `_` and `-`, at most 64"):
        Robot(ROBOT).rpc(name=bad)(lambda: None)


def test_names_are_unique_and_timeouts_positive():
    robot = Robot(ROBOT)
    robot.rpc(name="x" * 64)(lambda: None)
    with pytest.raises(PortalError.InvalidRpc, match="is declared twice"):
        robot.rpc(name="x" * 64)(lambda: None)
    for timeout in (0, -1):
        with pytest.raises(PortalError.InvalidRpc, match="`timeout` must be above 0"):
            robot.rpc(name="t", timeout=timeout)(lambda: None)
    assert list(robot.get_schema().rpcs) == ["x" * 64]


# --- tools -------------------------------------------------------------------


def _participant(robot: Robot) -> RobotParticipant:
    text = robot.get_raw_schema()
    info = ffi.RobotInfo(
        identity="robot", schema_name=ffi.schema_name(text), yaml=text, schema_json=ffi.schema_to_json(text)
    )
    return RobotParticipant(info, Operator())


def _every_hint_robot() -> Robot:
    robot = Robot(ROBOT)

    @robot.rpc
    def move_to(
        x: float,
        n: int,
        on: bool,
        label: str,
        mode: Literal["slow", "fast"] = "slow",
        tags: list[str] = [],  # noqa: B006
        extra: dict = {},  # noqa: B006
        weight: Optional[float] = None,
        path: Optional[list[Pose]] = None,
    ) -> str:
        """Move."""

    @robot.rpc
    def stop(call: RpcInvocationData) -> None:
        """Stop now."""

    return robot


def test_tool_schemas_are_the_rpcs_with_a_prefix():
    robot = _participant(_every_hint_robot())
    schemas = robot.get_rpc_tool_schemas(prefix="robot_")
    assert [s["name"] for s in schemas] == ["robot_move_to", "robot_stop"]
    assert schemas[1] == {
        "name": "robot_stop",
        "description": "Stop now.",
        "parameters": {"type": "object", "properties": {}},
    }
    assert schemas[0]["parameters"]["required"] == ["x", "n", "on", "label"]
    assert robot.get_rpc_tool_schemas()[0]["name"] == "move_to"


def test_livekit_agents_accepts_the_tools():
    from livekit.agents import llm
    from livekit.agents.llm.utils import prepare_function_arguments

    tools = _participant(_every_hint_robot()).get_rpc_tools(prefix="robot_")
    assert [t.info.name for t in tools] == ["robot_move_to", "robot_stop"]
    context = llm.ToolContext(tools)
    for provider in ("openai", "anthropic", "google", "aws"):
        assert len(context.parse_function_tools(provider)) == 2
    arguments = {"x": 1, "n": 2, "on": True, "label": "a", "path": [{"x": 1, "y": 2}]}
    assert prepare_function_arguments(fnc=tools[0], json_arguments=json.dumps(arguments)) == ((arguments,), {})


# --- a call: arguments and reply ---------------------------------------------


def _call(fn: Any, payload: str, *, caller: str = "op") -> str:
    """The reply the handler sends, or the RpcError it answers with."""
    declared = Declared.from_function(fn, None, None)
    data = ffi.RpcInvocationData(request_id="r", caller_identity=caller, payload=payload, response_timeout_ms=1000)
    return asyncio.run(_RpcHandlerAdapter(declared).handle(data))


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
        seen.append((path, call.caller_identity))

    assert _call(drive, '{"path": [{"x": 1, "y": 2}]}') == "null"
    assert seen == [([Pose(1.0, 2.0)], "op")]
    assert type(seen[0][0][0].x) is float


@pytest.mark.parametrize(
    "fn, payload, error",
    [
        (move_to, '{"x": 1}', "`y` is missing"),
        (move_to, '{"x": 1, "y": 2, "z": 3}', "`z` is not a parameter; it takes x, y, speed"),
        (move_to, '{"x": "far", "y": 2}', "`x` must be a number"),
        (follow, '{"path": [{"x": 1, "y": 2}, {"x": 1, "y": "up"}]}', "`path[1].y` must be a number"),
        (follow, '{"path": [{"x": 1}]}', "`path[0].y` is missing"),
        (follow, '{"path": [{"x": 1, "y": 2, "roll": 0}]}', "`path[0].roll` is not a parameter"),
        (follow, '{"path": [{"x": 1, "y": 2, "limits": {"low": 0}}]}', "`path[0].limits.high` is missing"),
        (follow, '{"path": {"x": 1}}', "`path` must be a list"),
        (count, '{"n": true}', "`n` must be an integer"),
        (count, '{"n": 1.5}', "`n` must be an integer"),
        (move_to, '{"x": true, "y": 2}', "`x` must be a number"),
        (toggle, '{"on": 1}', "`on` must be a boolean"),
        (move_to, '{"x": null, "y": 2}', "`x` must be a number"),
        (move_to, "{x: 1}", "the payload is not JSON"),
        (move_to, "[1, 2]", "the payload must be a JSON object of the arguments"),
        (move_to, '"x"', "the payload must be a JSON object of the arguments"),
    ],
    ids=[
        "missing", "unknown", "wrong-type", "nested-wrong-type", "nested-missing", "nested-unknown",
        "typeddict-missing", "not-a-list", "bool-for-int", "fraction-for-int", "bool-for-float",
        "int-for-bool", "null-for-float", "not-json", "a-list", "a-string",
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
        (None, "null"),
        ("done", '"done"'),
        (3, "3"),
        ({"a": [1, 2]}, '{"a": [1, 2]}'),
        ([Pose(1, 2)], '[{"x": 1, "y": 2, "yaw": 0.0, "limits": null}]'),
        (np.float32(0.5), "0.5"),
        (np.int64(7), "7"),
        (np.arange(3), "[0, 1, 2]"),
        (np.array([[1.5], [2.5]], dtype=np.float32), "[[1.5], [2.5]]"),
    ],
    ids=["none", "str", "int", "dict", "dataclasses", "np-float", "np-int", "np-array", "np-matrix"],
)
def test_the_return_value_is_sent_as_json(value, reply):
    async def answer() -> Any:
        return value

    assert _call(answer, "{}") == reply


@pytest.mark.parametrize("value", [object(), {1, 2}, float("nan"), Frame], ids=["object", "set", "nan", "class"])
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
