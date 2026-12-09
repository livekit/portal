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

"""The yaml is parsed by the Rust core; this module only names the result.
Every mapping is keyed by name, in the yaml's order."""
from __future__ import annotations

import json
import os
from dataclasses import dataclass, field
from typing import Any, Callable, Dict, List, Mapping, Optional, Union

from . import livekit_portal_ffi as _ffi

SchemaSource = Union[str, "os.PathLike[str]", Mapping[str, Any]]
"""A schema as a constructor takes it: the path of a yaml file, the yaml
text, or a dict of the same shape."""

TypedScalar = Union[bool, int, float]



@dataclass(frozen=True)
class Field:
    name: str
    dtype: str
    """`f64`, `f32`, `i32`, `i16`, `i8`, `u32`, `u16`, `u8` or `bool`."""
    meta: Dict[str, Any] = field(default_factory=dict)


@dataclass(frozen=True)
class Group:
    """A named set of state or action fields, sent at one rate."""

    name: str
    rate: float
    max_age_ms: float
    stall_behavior: str
    fields: Dict[str, Field]
    meta: Dict[str, Any] = field(default_factory=dict)


@dataclass(frozen=True)
class Video:
    name: str
    codec: str
    rate: float
    max_age_ms: float
    stall_behavior: str
    max_bitrate_kbps: Optional[int] = None
    simulcast: bool = False
    screencast: bool = False
    width: Optional[int] = None
    height: Optional[int] = None
    meta: Dict[str, Any] = field(default_factory=dict)


@dataclass(frozen=True)
class View:
    """Which state groups and cameras an observation holds, and how often
    one is built."""

    name: str
    rate: float
    include: List[str]
    tick: Optional[str] = None
    """The entry of `include` whose samples time the observations. `None`
    is the first state group, or the first camera in a view of cameras."""


@dataclass(frozen=True)
class Rpc:
    """An RPC a peer declared in code, as its stored schema lists it."""

    name: str
    description: str
    params: Dict[str, Any]
    """JSON Schema of the arguments, a JSON object."""
    timeout: float
    """Seconds a caller waits."""
    active_operator_only: bool


@dataclass(frozen=True)
class RobotSchema:
    meta: Dict[str, Any]
    state: Dict[str, Group]
    action: Dict[str, Group]
    telemetry: Dict[str, Field]
    videos: Dict[str, Video]
    views: Dict[str, View]
    rpcs: Dict[str, Rpc]

    @classmethod
    def parse(cls, schema: SchemaSource) -> "RobotSchema":
        """Parse a schema. Raises `PortalError.Schema` if it is not valid."""
        return cls._from_json(_ffi.schema_to_json(schema_text(schema)))

    @classmethod
    def _from_json(cls, text: str) -> "RobotSchema":
        doc = json.loads(text)

        def fields(items: List[Dict[str, Any]]) -> Dict[str, Field]:
            return {f["name"]: Field(**f) for f in items}

        def groups(items: List[Dict[str, Any]]) -> Dict[str, Group]:
            return {g["name"]: Group(**{**g, "fields": fields(g["fields"])}) for g in items}

        return cls(
            meta=doc["meta"],
            state=groups(doc["state"]),
            action=groups(doc["action"]),
            telemetry=fields(doc["telemetry"]),
            videos={v["name"]: Video(**v) for v in doc["videos"]},
            views={v["name"]: View(**v) for v in doc["views"]},
            rpcs={r["name"]: Rpc(**r) for r in doc["rpcs"]},
        )

    def state_fields(self) -> Dict[str, Field]:
        return {name: f for g in self.state.values() for name, f in g.fields.items()}

    def action_fields(self) -> Dict[str, Field]:
        return {name: f for g in self.action.values() for name, f in g.fields.items()}


@dataclass(frozen=True)
class ParticipantSchema:
    """How an operator or observer describes itself. The data sections
    (`state`, `action`, `videos`, `views`) belong to the robot's schema."""

    role: str
    """`operator` or `observer`."""
    meta: Dict[str, Any]
    rpcs: Dict[str, Rpc]

    @classmethod
    def parse(cls, schema: SchemaSource) -> "ParticipantSchema":
        """Parse a schema. Raises `PortalError.Schema` if it is not valid,
        or if its `role` is `robot`."""
        return cls._from_json(_ffi.participant_schema_to_json(schema_text(schema)))

    @classmethod
    def _from_json(cls, text: str) -> "ParticipantSchema":
        doc = json.loads(text)
        rpcs = {r["name"]: Rpc(**r) for r in doc["rpcs"]}
        return cls(role=doc["role"], meta=doc["meta"], rpcs=rpcs)


def schema_text(schema: SchemaSource) -> str:
    """A dict is written one top-level key per line, each value as JSON: yaml
    that the RPCs declared in code can be appended to."""
    if isinstance(schema, Mapping):
        return "".join(f"{json.dumps(key)}: {json.dumps(value)}\n" for key, value in schema.items())
    if isinstance(schema, os.PathLike):
        with open(schema, encoding="utf-8") as f:
            return f.read()
    if not isinstance(schema, str):
        raise TypeError(f"a schema is a path, yaml text or a dict, not {type(schema).__name__}")
    # Yaml text always has a `key:` in it, a path to a yaml file never a newline.
    if "\n" in schema or ": " in schema:
        return schema
    with open(schema, encoding="utf-8") as f:
        return f.read()
