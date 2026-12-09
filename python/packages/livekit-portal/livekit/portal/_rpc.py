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

"""RPCs declared in code. A function's type hints become the JSON Schema of
its arguments, and a call's JSON payload is checked against them. Hints are
Python's alone, so this is the one place that reads them."""
from __future__ import annotations

import dataclasses
import inspect
import json
import types
import typing
from typing import Any, Callable, Dict, List, Literal, Optional, Tuple, Union

import numpy as np

from . import livekit_portal_ffi as _ffi

_SCALARS: Dict[type, Tuple[str, str]] = {
    bool: ("boolean", "a boolean"),
    int: ("integer", "an integer"),
    float: ("number", "a number"),
    str: ("string", "a string"),
}
# `Required[...]` and `NotRequired[...]` mark TypedDict keys; the key sets say the same.
_KEY_MARKS = tuple(m for m in (getattr(typing, "Required", None), getattr(typing, "NotRequired", None)) if m)


@dataclasses.dataclass(frozen=True)
class RpcInvocationData:
    """A call to an RPC this peer declared."""

    request_id: str
    caller_identity: str
    payload: str
    response_timeout: float
    """Seconds the caller waits."""

    @classmethod
    def _from_ffi(cls, data: _ffi.RpcInvocationData) -> "RpcInvocationData":
        return cls(data.request_id, data.caller_identity, data.payload, data.response_timeout_ms / 1000)


class InvalidArguments(ValueError):
    pass


class UnsupportedType(TypeError):
    def __init__(self, hint: Any) -> None:
        super().__init__(getattr(hint, "__name__", None) or repr(hint))


def _hints(obj: Any) -> Dict[str, Any]:
    return typing.get_type_hints(obj, include_extras=True)


def _unwrap(hint: Any) -> Tuple[Any, Optional[str]]:
    """The type under `Annotated`, and its description."""
    if typing.get_origin(hint) in _KEY_MARKS:
        hint = typing.get_args(hint)[0]
    if typing.get_origin(hint) is typing.Annotated:
        inner, *extras = typing.get_args(hint)
        text = next((e for e in extras if isinstance(e, str)), None)
        return _unwrap(inner)[0], text
    return hint, None


def _optional(hint: Any) -> Optional[Any]:
    """`T` of `Optional[T]`."""
    if typing.get_origin(hint) not in (Union, types.UnionType):
        return None
    args = [a for a in typing.get_args(hint) if a is not type(None)]
    if len(args) != 1 or len(args) == len(typing.get_args(hint)):
        raise UnsupportedType(hint)
    return args[0]


def _fields(cls: Any) -> Tuple[Dict[str, Any], set]:
    """A dataclass's or TypedDict's keys with their hints, and the required ones."""
    hints = _hints(cls)
    if typing.is_typeddict(cls):
        return hints, set(cls.__required_keys__)
    fields = [f for f in dataclasses.fields(cls) if f.init]
    required = {
        f.name for f in fields if f.default is dataclasses.MISSING and f.default_factory is dataclasses.MISSING
    }
    return {f.name: hints[f.name] for f in fields}, required


def _is_object(hint: Any) -> bool:
    return isinstance(hint, type) and (dataclasses.is_dataclass(hint) or typing.is_typeddict(hint))


def _object_schema(properties: Dict[str, Any], required: List[str]) -> Dict[str, Any]:
    schema: Dict[str, Any] = {"type": "object", "properties": properties}
    if required:
        schema["required"] = required
    return schema


def type_schema(hint: Any, seen: Tuple[Any, ...] = ()) -> Dict[str, Any]:
    """The JSON Schema of a type hint. Raises `UnsupportedType`."""
    hint, description = _unwrap(hint)
    schema = _bare_schema(hint, seen)
    if description is not None:
        schema["description"] = description
    return schema


def _bare_schema(hint: Any, seen: Tuple[Any, ...]) -> Dict[str, Any]:
    if hint in _SCALARS:
        return {"type": _SCALARS[hint][0]}
    inner = _optional(hint)
    if inner is not None:
        return {"anyOf": [type_schema(inner, seen), {"type": "null"}]}
    origin, args = typing.get_origin(hint), typing.get_args(hint)
    if origin is Literal:
        if not all(type(a) in _SCALARS for a in args):
            raise UnsupportedType(hint)
        kinds = {_SCALARS[type(a)][0] for a in args}
        schema: Dict[str, Any] = {"enum": list(args)}
        return {"type": kinds.pop(), **schema} if len(kinds) == 1 else schema
    if hint is list or origin is list:
        return {"type": "array", **({"items": type_schema(args[0], seen)} if args else {})}
    if hint is dict or origin is dict:
        if args and args[0] is not str:
            raise UnsupportedType(hint)
        return {"type": "object", **({"additionalProperties": type_schema(args[1], seen)} if args else {})}
    if _is_object(hint):
        if hint in seen:
            raise UnsupportedType(hint)
        fields, required = _fields(hint)
        defaults = {f.name: f.default for f in dataclasses.fields(hint)} if dataclasses.is_dataclass(hint) else {}
        properties = {}
        for key, field_hint in fields.items():
            properties[key] = type_schema(field_hint, seen + (hint,))
            if defaults.get(key, dataclasses.MISSING) is not dataclasses.MISSING:
                properties[key]["default"] = to_json_value(defaults[key])
        return _object_schema(properties, [k for k in fields if k in required])
    raise UnsupportedType(hint)


def _describe(hint: Any) -> str:
    """What a value of the type must be, for an error."""
    hint, _ = _unwrap(hint)
    if hint in _SCALARS:
        return _SCALARS[hint][1]
    if typing.get_origin(hint) is Literal:
        return "one of " + ", ".join(json.dumps(a) for a in typing.get_args(hint))
    if hint is list or typing.get_origin(hint) is list:
        return "a list"
    return "an object"


def check(value: Any, hint: Any, path: str) -> Any:
    """`value`, decoded from JSON, as the type asks: a dataclass is built from
    its object. Raises `InvalidArguments` naming `path`."""
    hint, _ = _unwrap(hint)
    inner = _optional(hint)
    if inner is not None:
        return None if value is None else check(value, inner, path)
    wrong = InvalidArguments(f"`{path}` must be {_describe(hint)}")
    origin, args = typing.get_origin(hint), typing.get_args(hint)
    if hint is bool or hint is str:
        if type(value) is not hint:
            raise wrong
        return value
    if hint is int:
        # JSON has one number type: 2.0 is the integer 2.
        if isinstance(value, float) and value.is_integer():
            return int(value)
        if type(value) is not int:
            raise wrong
        return value
    if hint is float:
        if type(value) not in (int, float):
            raise wrong
        return float(value)
    if origin is Literal:
        if not any(value == a and type(value) is type(a) for a in args):
            raise wrong
        return value
    if hint is list or origin is list:
        if not isinstance(value, list):
            raise wrong
        return value if not args else [check(v, args[0], f"{path}[{i}]") for i, v in enumerate(value)]
    if hint is dict or origin is dict:
        if not isinstance(value, dict):
            raise wrong
        return value if not args else {k: check(v, args[1], f"{path}.{k}") for k, v in value.items()}
    if not isinstance(value, dict):
        raise wrong
    fields, required = _fields(hint)
    checked = check_object(value, fields, required, f"{path}.")
    return checked if typing.is_typeddict(hint) else hint(**checked)


def check_object(value: Dict[str, Any], fields: Dict[str, Any], required: set, prefix: str = "") -> Dict[str, Any]:
    unknown = next((k for k in value if k not in fields), None)
    if unknown is not None:
        raise InvalidArguments(f"`{prefix}{unknown}` is not a parameter; it takes {', '.join(fields) or 'none'}")
    missing = next((k for k in fields if k in required and k not in value), None)
    if missing is not None:
        raise InvalidArguments(f"`{prefix}{missing}` is missing")
    return {k: check(v, fields[k], f"{prefix}{k}") for k, v in value.items()}


def _encode(value: Any) -> Any:
    if isinstance(value, (np.generic, np.ndarray)):
        return value.tolist()
    if dataclasses.is_dataclass(value) and not isinstance(value, type):
        return {f.name: getattr(value, f.name) for f in dataclasses.fields(value)}
    raise TypeError(f"{type(value).__name__} is not JSON serializable")


def to_json(value: Any) -> str:
    """Raises `TypeError` or `ValueError` for a value JSON cannot hold."""
    return json.dumps(value, default=_encode, allow_nan=False)


def to_json_value(value: Any) -> Any:
    return json.loads(to_json(value))


@dataclasses.dataclass
class Declared:
    """A function as an RPC: its name, description and the schema of its
    keyword arguments."""

    fn: Callable[..., Any]
    name: str
    description: str
    params: Dict[str, Any]
    fields: Dict[str, Any]
    required: set
    call_param: Optional[str]
    """The parameter that receives the `RpcInvocationData`."""

    @classmethod
    def from_function(cls, fn: Callable[..., Any], name: Optional[str], description: Optional[str]) -> "Declared":
        name = fn.__name__ if name is None else name
        try:
            hints = _hints(fn)
        except Exception as e:  # noqa: BLE001
            raise TypeError(f"{name}: cannot read its type hints: {e}") from e
        fields: Dict[str, Any] = {}
        properties: Dict[str, Any] = {}
        required: List[str] = []
        call_param = None
        for param in inspect.signature(fn).parameters.values():
            if param.kind in (param.VAR_POSITIONAL, param.VAR_KEYWORD):
                star = "*" if param.kind is param.VAR_POSITIONAL else "**"
                raise TypeError(f"{name}: `{star}{param.name}` cannot be an RPC parameter; name each one")
            if param.kind is param.POSITIONAL_ONLY:
                raise TypeError(f"{name}: parameter `{param.name}` is positional-only; RPC arguments are named")
            if param.name not in hints:
                raise TypeError(f"{name}: parameter `{param.name}` has no type hint")
            hint = hints[param.name]
            if _unwrap(hint)[0] is RpcInvocationData:
                call_param = param.name
                continue
            try:
                schema = type_schema(hint)
            except UnsupportedType as e:
                raise TypeError(f"{name}: parameter `{param.name}` has a type an RPC cannot take: {e}") from None
            if param.default is param.empty:
                required.append(param.name)
            else:
                try:
                    schema["default"] = to_json_value(param.default)
                except (TypeError, ValueError) as e:
                    raise TypeError(f"{name}: the default of `{param.name}` cannot be written as JSON: {e}") from None
            fields[param.name] = hint
            properties[param.name] = schema
        return cls(
            fn=fn,
            name=name,
            description=(inspect.getdoc(fn) or "") if description is None else description,
            params=_object_schema(properties, required),
            fields=fields,
            required=set(required),
            call_param=call_param,
        )

    def arguments(self, data: RpcInvocationData) -> Dict[str, Any]:
        """The keyword arguments of a call. Raises `InvalidArguments`."""
        payload = data.payload
        try:
            value = json.loads(payload) if payload.strip() else {}
        except json.JSONDecodeError as e:
            raise InvalidArguments(f"the payload is not JSON: {e}") from None
        if not isinstance(value, dict):
            raise InvalidArguments(f"the payload must be a JSON object of the arguments, not {payload[:40]}")
        kwargs = check_object(value, self.fields, self.required)
        if self.call_param is not None:
            kwargs[self.call_param] = data
        return kwargs
