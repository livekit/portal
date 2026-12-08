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

"""LiveKit Portal: a robot, its operators and observers in one LiveKit room.

The protocol lives in the Rust core. This module maps its types to Python
and hops its callbacks onto the asyncio loop.
"""
from __future__ import annotations

import asyncio
import json
import logging
import threading
import weakref
import traceback
from dataclasses import dataclass
from typing import Any, Callable, Dict, List, Mapping, Optional, Union

import numpy as np

from . import livekit_portal_ffi as _ffi
from ._frame import frame_bytes_to_numpy_rgb
from ._recording import ObserverMetrics, Recorder, SessionInfo, Sink, _Converters
from ._schema import (
    Casts,
    Field,
    Group,
    ParticipantSchema,
    RobotSchema,
    Rpc,
    SchemaSource,
    TypedScalar,
    Video,
    View,
    cast,
    check,
    schema_text,
)

_log = logging.getLogger(__name__)

Role = _ffi.Role
Source = _ffi.Source
ActionSubscription = _ffi.ActionSubscription
TimeSyncSource = _ffi.TimeSyncSource
VideoFrameData = _ffi.VideoFrame
ObservationDrop = _ffi.ObservationDrop
PortalMetrics = _ffi.PortalMetrics
SyncMetrics = _ffi.SyncMetrics
TransportMetrics = _ffi.TransportMetrics
RttMetrics = _ffi.RttMetrics
TimeSyncMetrics = _ffi.TimeSyncMetrics
PolicyMetrics = _ffi.PolicyMetrics
PortalError = _ffi.PortalError
RpcInvocationData = _ffi.RpcInvocationData
RpcError = _ffi.RpcError

PROTOCOL_VERSION = "4"


@dataclass(frozen=True, slots=True)
class GroupSample:
    values: Dict[str, TypedScalar]
    timestamp_us: int
    """The sample's own timestamp, at or before the observation's."""
    source: "Source"
    """`LIVE`, `HELD` (older than `max_age`, kept by `stall_behavior: hold`)
    or `OMITTED` (zeros, `stall_behavior: omit`)."""

    @property
    def ts(self) -> int:
        return self.timestamp_us


@dataclass(frozen=True, slots=True)
class Observation:
    """What a view saw at `timestamp_us`: from each of its state groups and
    cameras, the newest sample stamped at or before that time."""

    view: str
    timestamp_us: int
    """Pass this as `in_reply_to_ts_us` when answering with an action."""
    groups: Dict[str, GroupSample]
    frames: Dict[str, VideoFrameData]

    @property
    def state(self) -> Dict[str, TypedScalar]:
        """Every field of every group in one dict. Field names are unique
        across groups."""
        return {name: v for group in self.groups.values() for name, v in group.values.items()}


@dataclass(frozen=True, slots=True)
class Action:
    group: str
    values: Dict[str, TypedScalar]
    timestamp_us: int
    sender: str
    active: bool
    """Whether `sender` was the active operator when it arrived. `False`
    marks an action the robot ignored, seen only with
    `action_subscription="all"`."""
    in_reply_to_ts_us: Optional[int] = None
    """Timestamp of the observation this action answers, if any."""

    @property
    def ts(self) -> int:
        return self.timestamp_us


@dataclass(frozen=True, slots=True)
class State:
    group: str
    values: Dict[str, TypedScalar]
    timestamp_us: int


@dataclass(frozen=True, slots=True)
class Telemetry:
    """A telemetry sample from any peer. Never part of an observation."""

    values: Dict[str, TypedScalar]
    timestamp_us: int
    sender: str


@dataclass(frozen=True, slots=True)
class Keypoint:
    """An annotation: `{type, payload}`, which Portal delivers and never
    interprets. `timestamp_us` is where the mark belongs, on the robot's
    clock."""

    type: str
    payload: Dict[str, Any]
    timestamp_us: int
    sender: str


def _wrap_keypoint(keypoint: _ffi.Keypoint) -> Keypoint:
    return Keypoint(
        type=keypoint.kind,
        payload=json.loads(keypoint.payload_json),
        timestamp_us=keypoint.timestamp_us,
        sender=keypoint.sender,
    )


def _to_enum(enum: Any, value: Any) -> Any:
    if isinstance(value, enum):
        return value
    try:
        return enum[str(value).upper()]
    except KeyError:
        names = ", ".join(repr(m.name.lower()) for m in enum)
        raise ValueError(f"{value!r} is not one of {names}") from None


class _Dispatcher(_ffi.PortalCallbacks):
    """Rust calls these on its own threads. User code never runs there: it
    would stall the receive path, and calling back in could deadlock."""

    def __init__(self, casts: Casts) -> None:
        self.casts = casts
        self.loop: Optional[asyncio.AbstractEventLoop] = None
        self.callbacks: Dict[str, Callable[..., Any]] = {}
        self.view_callbacks: Dict[str, Callable[[Observation], Any]] = {}
        self.video_callbacks: Dict[str, Callable[[str, VideoFrameData], Any]] = {}
        # Recording tap: sees every raw record on the delivering thread.
        self.tap: Optional[Callable[[str, Any], None]] = None
        # Runs first on a robot change, on the delivering thread.
        self.robot_hook: Optional[Callable[[Optional[_ffi.RobotInfo]], Any]] = None

    def _schedule(self, cb: Callable[..., Any], *args: Any) -> None:
        loop = self.loop
        if loop is None:
            _safely_call(cb, *args)
        else:
            loop.call_soon_threadsafe(_safely_call, cb, *args)

    def _fire(self, name: str, *args: Any) -> None:
        cb = self.callbacks.get(name)
        if cb is not None:
            self._schedule(cb, *args)

    def _tap(self, kind: str, item: Any) -> None:
        tap = self.tap
        if tap is not None:
            tap(kind, item)

    def wrap_action(self, a: _ffi.Action) -> Action:
        return Action(
            group=a.group,
            values=cast(a.values, self.casts.action),
            timestamp_us=a.timestamp_us,
            in_reply_to_ts_us=a.in_reply_to_ts_us,
            sender=a.sender,
            active=a.active,
        )

    def wrap_state(self, s: _ffi.State) -> State:
        return State(s.group, cast(s.values, self.casts.state), s.timestamp_us)

    def wrap_telemetry(self, t: _ffi.Telemetry) -> Telemetry:
        return Telemetry(cast(t.values, self.casts.telemetry), t.timestamp_us, t.sender)

    def wrap_observation(self, o: _ffi.Observation) -> Observation:
        casters = self.casts.state
        groups = {
            name: GroupSample(cast(g.values, casters), g.timestamp_us, g.source)
            for name, g in o.groups.items()
        }
        return Observation(o.view, o.timestamp_us, groups, o.frames)

    def on_action(self, action: _ffi.Action) -> None:
        self._tap("action", action)
        if "action" in self.callbacks:
            self._fire("action", self.wrap_action(action))

    def on_state(self, state: _ffi.State) -> None:
        self._tap("state", state)
        if "state" in self.callbacks:
            self._fire("state", self.wrap_state(state))

    def on_observation(self, observation: _ffi.Observation) -> None:
        every = self.callbacks.get("observation")
        one = self.view_callbacks.get(observation.view)
        if every is None and one is None:
            return
        wrapped = self.wrap_observation(observation)
        for cb in (one, every):
            if cb is not None:
                self._schedule(cb, wrapped)

    def on_observation_dropped(self, dropped: ObservationDrop) -> None:
        self._fire("observation_dropped", dropped)

    def on_video_frame(self, track_name: str, frame: VideoFrameData) -> None:
        self._tap("frame", (track_name, frame))
        cb = self.video_callbacks.get(track_name)
        if cb is not None:
            self._schedule(cb, track_name, frame)

    def on_operator_joined(self, identity: str) -> None:
        self._fire("operator_joined", identity)

    def on_operator_left(self, identity: str) -> None:
        self._fire("operator_left", identity)

    def on_active_operator_changed(self, identity: Optional[str]) -> None:
        self._fire("active_operator_changed", identity)

    def on_time_synced(self) -> None:
        self._fire("time_synced")

    def on_keypoint(self, keypoint: _ffi.Keypoint) -> None:
        self._tap("keypoint", keypoint)
        if "keypoint" in self.callbacks:
            self._fire("keypoint", _wrap_keypoint(keypoint))

    def on_telemetry(self, telemetry: _ffi.Telemetry) -> None:
        self._tap("telemetry", telemetry)
        if "telemetry" in self.callbacks:
            self._fire("telemetry", self.wrap_telemetry(telemetry))

    def on_robot_changed(self, robot: Optional[_ffi.RobotInfo]) -> None:
        hook = self.robot_hook
        if hook is not None:
            hook(robot)


_uniffi_bound_loop: Optional[asyncio.AbstractEventLoop] = None
_uniffi_bound_loop_lock = threading.Lock()


def _safely_call(cb: Callable[..., Any], *args: Any) -> None:
    try:
        result = cb(*args)
        if asyncio.iscoroutine(result):
            asyncio.ensure_future(result)
    except BaseException:  # noqa: BLE001
        traceback.print_exc()


class _RpcHandlerAdapter(_ffi.RpcHandler):
    """`RpcError.Error` reaches the caller as is; any other exception becomes
    an application error (code 1500)."""

    def __init__(self, callback: Callable[[RpcInvocationData], Any]) -> None:
        super().__init__()
        self._callback = callback

    async def handle(self, data: RpcInvocationData) -> str:
        try:
            result = self._callback(data)
            if asyncio.iscoroutine(result):
                return await result
            return result  # type: ignore[return-value]
        except (_ffi.RpcError, asyncio.CancelledError):
            raise
        except Exception as e:  # noqa: BLE001
            traceback.print_exc()
            raise _ffi.RpcError.Error(
                code=1500, message=f"handler raised {type(e).__name__}: {e}", data=None
            ) from e


class _Peer:
    _role: "Role"

    def __init__(
        self,
        schema: Optional[SchemaSource],
        *,
        robot_schema: Optional[SchemaSource] = None,
        e2ee_key: Optional[bytes] = None,
        time_sync_source: Union["TimeSyncSource", str] = "portal",
        action_subscription: Union["ActionSubscription", str] = "none",
        _clock_skew_us: int = 0,
    ) -> None:
        self._raw_schema = None if schema is None else schema_text(schema)
        expected = None if robot_schema is None else schema_text(robot_schema)
        self._time_sync_source = _to_enum(TimeSyncSource, time_sync_source)
        options = _ffi.Options(
            e2ee_key=e2ee_key,
            time_sync_source=self._time_sync_source,
            action_subscription=_to_enum(ActionSubscription, action_subscription),
            clock_skew_us=_clock_skew_us,
        )
        self._dispatcher = _Dispatcher(Casts())
        self._inner = _ffi.Portal(
            self._role, self._raw_schema, expected, options, self._dispatcher
        )

    async def connect(self, url: str, token: str) -> None:
        """Join the room. The token needs `canUpdateOwnMetadata`: a peer
        announces its role as participant attributes."""
        loop = asyncio.get_running_loop()
        self._dispatcher.loop = loop
        # UniFFI's async-trait dispatch (RPC handlers) is process-global, so
        # peers on different loops in one process collide.
        global _uniffi_bound_loop
        with _uniffi_bound_loop_lock:
            if _uniffi_bound_loop is not loop:
                if _uniffi_bound_loop is not None and _uniffi_bound_loop.is_running():
                    _log.warning(
                        "livekit-portal: peers bound to different asyncio loops in one process; "
                        "every awaited call and RPC handler runs on the most recently connected "
                        "loop, so keep all peers of a process on one loop"
                    )
                _uniffi_bound_loop = loop
                _ffi.uniffi_set_default_event_loop(loop)
        await self._inner.connect(url, token)

    async def disconnect(self) -> None:
        await self._inner.disconnect()

    def close(self) -> None:
        """Nothing to do: the Rust side is freed with the last reference."""

    @property
    def role(self) -> "Role":
        return self._role

    @property
    def identity(self) -> Optional[str]:
        """`None` until connected."""
        return self._inner.identity()

    def get_time_us(self) -> int:
        """Now, in microseconds on the robot's clock. Before the first sync
        it is local time. After it, it goes backwards only when the robot's
        clock turns out more than 1 s behind, as after a robot restart."""
        return self._inner.get_time_us()

    def is_time_synced(self) -> bool:
        return self._inner.is_time_synced()

    def on_time_synced(self, callback: Callable[[], Any]) -> None:
        """Fires on the first sync with the robot's clock and on each resync."""
        self._dispatcher.callbacks["time_synced"] = callback

    def send_telemetry(self, values: Mapping[str, Any], timestamp_us: Optional[int] = None) -> None:
        """Send the schema's `telemetry:` fields. A field left out carries
        forward its last sent value."""
        self._inner.send_telemetry(check(values, self._dispatcher.casts.telemetry), timestamp_us)

    def get_telemetry(self, sender: str) -> Optional[Telemetry]:
        raw = self._inner.get_telemetry(sender)
        return None if raw is None else self._dispatcher.wrap_telemetry(raw)

    def on_telemetry(self, callback: Callable[[Telemetry], Any]) -> None:
        self._dispatcher.callbacks["telemetry"] = callback

    async def send_keypoint(
        self,
        type: str,
        payload: Optional[Dict[str, Any]] = None,
        timestamp_us: Optional[int] = None,
    ) -> List[str]:
        """Send an annotation to everyone in the room, this peer included.
        `timestamp_us` defaults to `get_time_us()`.

        Returns the observers present: an empty list means no one recorded
        it. Must fit in one data packet, about 64 KB on a default server."""
        if not isinstance(type, str):
            raise TypeError(f"keypoint type must be a str, got {type.__class__.__name__}")
        if payload is None:
            payload = {}
        if not isinstance(payload, dict):
            raise TypeError(f"keypoint payload must be a dict, got {payload.__class__.__name__}")
        return list(await self._inner.send_keypoint(type, json.dumps(payload), timestamp_us))

    def on_keypoint(self, callback: Callable[[Keypoint], Any]) -> None:
        self._dispatcher.callbacks["keypoint"] = callback

    def get_operator_participants(self) -> List["Participant"]:
        """The operators in the room, this peer excluded, each with its
        schema if it declared one. An operator that announced a schema is
        listed once the schema has arrived."""
        return [Participant(info, self) for info in self._inner.get_operator_participants()]

    def get_observer_participants(self) -> List["Participant"]:
        """The observers in the room, as `get_operator_participants`."""
        return [Participant(info, self) for info in self._inner.get_observer_participants()]

    async def find_operator_participant(self, identity: str, timeout: float = 10.0) -> "Participant":
        """Wait for the operator `identity` to join, and for its schema if
        it announced one. Raises `PortalError.NoParticipant` after
        `timeout` seconds."""
        info = await self._inner.find_operator_participant(identity, int(timeout * 1000))
        return Participant(info, self)

    async def find_observer_participant(self, identity: str, timeout: float = 10.0) -> "Participant":
        """As `find_operator_participant`, for an observer."""
        info = await self._inner.find_observer_participant(identity, int(timeout * 1000))
        return Participant(info, self)

    def get_active_operator(self) -> Optional[str]:
        """The operator whose actions the robot executes, if any."""
        return self._inner.get_active_operator()

    async def set_active_operator(self, identity: Optional[str]) -> None:
        """Choose whose actions the robot executes. `None` makes it drop
        every action. On an operator or observer this asks the robot."""
        await self._inner.set_active_operator(identity)

    def on_operator_joined(self, callback: Callable[[str], Any]) -> None:
        self._dispatcher.callbacks["operator_joined"] = callback

    def on_operator_left(self, callback: Callable[[str], Any]) -> None:
        """The active operator is not cleared when it leaves, so the same
        identity resumes control when it comes back."""
        self._dispatcher.callbacks["operator_left"] = callback

    def on_active_operator_changed(self, callback: Callable[[Optional[str]], Any]) -> None:
        self._dispatcher.callbacks["active_operator_changed"] = callback

    def register_rpc_method(self, method: str, handler: Callable[[RpcInvocationData], Any]) -> None:
        """`handler` is a `def` or `async def` returning `str`, run on this
        peer's asyncio loop. A robot registers every RPC its schema declares
        before it connects."""
        self._inner.register_rpc_method(method, _RpcHandlerAdapter(handler))

    def unregister_rpc_method(self, method: str) -> None:
        self._inner.unregister_rpc_method(method)

    async def perform_rpc(
        self,
        method: str,
        payload: str = "",
        destination: Optional[str] = None,
        response_timeout_ms: Optional[int] = None,
    ) -> str:
        """Call `method` on a peer. Without `destination` the call goes to
        the robot (from an operator or observer) or the active operator
        (from the robot)."""
        return await self._inner.perform_rpc(destination, method, payload, response_timeout_ms)

    def get_metrics(self) -> PortalMetrics:
        return self._inner.get_metrics()

    def reset_metrics(self) -> None:
        self._inner.reset_metrics()


class Robot(_Peer):
    """The robot. `schema` is the path of its yaml, the yaml text, or a dict
    of the same shape; it is stored in the room at connect."""

    _role = Role.ROBOT

    def __init__(
        self,
        schema: SchemaSource,
        *,
        e2ee_key: Optional[bytes] = None,
        time_sync_source: Union["TimeSyncSource", str] = "portal",
        _clock_skew_us: int = 0,
    ) -> None:
        super().__init__(
            schema,
            e2ee_key=e2ee_key,
            time_sync_source=time_sync_source,
            _clock_skew_us=_clock_skew_us,
        )
        self._schema = RobotSchema.parse(self._raw_schema)
        self._dispatcher.casts = Casts(self._schema)

    def get_schema(self) -> RobotSchema:
        return self._schema

    def get_raw_schema(self) -> str:
        """The schema as written, comments included."""
        return self._raw_schema  # type: ignore[return-value]

    def send_state(
        self,
        values: Mapping[str, Any],
        *,
        group: Optional[str] = None,
        timestamp_us: Optional[int] = None,
    ) -> None:
        """Send state. `values` may span several groups: each group whose
        fields are all there is sent, at most at its declared rate, so one
        call per control tick is enough. With `group`, only that group."""
        self._inner.send_state(check(values, self._dispatcher.casts.state), group, timestamp_us)

    def send_video_frame(
        self,
        track_name: str,
        frame: Any,
        width: Optional[int] = None,
        height: Optional[int] = None,
        timestamp_us: Optional[int] = None,
    ) -> None:
        """Send one RGB frame of a camera: an `(H, W, 3)` uint8 array, or
        raw bytes with `width` and `height`. Frames beyond the camera's
        declared rate are skipped."""
        if isinstance(frame, np.ndarray):
            if frame.dtype != np.uint8 or frame.ndim != 3 or frame.shape[2] != 3:
                raise ValueError(
                    f"numpy RGB frame must be uint8 with shape (H, W, 3); got dtype={frame.dtype}, "
                    f"shape={frame.shape}"
                )
            h, w, _ = frame.shape
            if width is not None and width != w:
                raise ValueError(f"width mismatch: array is {w}, argument is {width}")
            if height is not None and height != h:
                raise ValueError(f"height mismatch: array is {h}, argument is {height}")
            rgb = frame.tobytes()
        elif isinstance(frame, (bytes, bytearray, memoryview)):
            if width is None or height is None:
                raise ValueError("width and height are required when frame is raw bytes")
            expected = width * height * 3
            if len(frame) != expected:
                raise ValueError(
                    f"raw RGB frame size mismatch: expected {expected} bytes "
                    f"(W*H*3 = {width}*{height}*3), got {len(frame)}"
                )
            rgb, w, h = (frame if isinstance(frame, bytes) else bytes(frame)), width, height
        else:
            raise TypeError(
                f"unsupported frame type: {type(frame).__name__}. "
                "Pass bytes or np.ndarray (H,W,3) uint8."
            )
        self._inner.send_video_frame(track_name, rgb, w, h, timestamp_us)

    def get_action(self) -> Dict[str, Action]:
        """The newest action of each group from the active operator. A group
        older than its `max_age` is left out: a missing key means stop."""
        wrap = self._dispatcher.wrap_action
        return {group: wrap(a) for group, a in self._inner.get_actions().items()}

    def on_action(self, callback: Callable[[Action], Any]) -> None:
        self._dispatcher.callbacks["action"] = callback


def _rpc_tools(owner: "_Peer", identity: str, specs: List[Dict[str, Any]]) -> List[Any]:
    try:
        from livekit.agents import function_tool
    except ImportError as e:
        raise ImportError(
            "get_rpc_tools() builds LiveKit Agents tools: install `livekit-agents`, "
            "or use get_rpc_tool_schemas() with another framework"
        ) from e

    def tool(spec: Dict[str, Any]) -> Any:
        async def call(raw_arguments: Dict[str, Any]) -> str:
            return await owner.perform_rpc(
                spec["name"], json.dumps(raw_arguments), destination=identity
            )

        return function_tool(call, raw_schema=spec)

    return [tool(spec) for spec in specs]


class Participant:
    """An operator or observer, as any other peer sees it."""

    def __init__(self, info: _ffi.ParticipantInfo, owner: "_Peer") -> None:
        self._info = info
        self._owner = owner

    def __repr__(self) -> str:
        return f"Participant({self.identity!r}, {self.role.name.lower()})"

    @property
    def identity(self) -> str:
        return self._info.identity

    @property
    def role(self) -> "Role":
        return self._info.role

    def get_schema(self) -> Optional[ParticipantSchema]:
        """`None` if it declared no schema."""
        text = self._info.schema_json
        return None if text is None else ParticipantSchema._from_json(text)

    def get_raw_schema(self) -> Optional[str]:
        """The yaml as the participant wrote it, comments included."""
        return self._info.yaml

    def get_rpc_tool_schemas(self) -> List[Dict[str, Any]]:
        """Every RPC its schema declares, as `{name, description,
        parameters}` tool definitions. Empty without a schema."""
        return json.loads(self._info.rpc_tools_json)

    def get_rpc_tools(self) -> List[Any]:
        """One LiveKit Agents function tool per RPC its schema declares.
        Needs `livekit-agents`."""
        return _rpc_tools(self._owner, self.identity, self.get_rpc_tool_schemas())


class RobotParticipant:
    def __init__(self, info: _ffi.RobotInfo, owner: "_Remote") -> None:
        self._info = info
        self._owner = owner
        self._schema: Optional[RobotSchema] = None

    @property
    def identity(self) -> str:
        return self._info.identity

    @property
    def schema_name(self) -> str:
        """The name the schema is stored under: `portal/` and a hash of it."""
        return self._info.schema_name

    def get_schema(self) -> RobotSchema:
        if self._schema is None:
            self._schema = RobotSchema._from_json(self._info.schema_json)
        return self._schema

    def get_raw_schema(self) -> str:
        """The yaml as the robot wrote it, comments included: what to hand
        a model as context."""
        return self._info.yaml

    def on_change(self, callback: Callable[[Optional["RobotParticipant"]], Any]) -> None:
        """Fire when the robot comes back with a different schema, or
        leaves (`None`). This object keeps describing the old robot."""
        self._owner._dispatcher.callbacks["robot_changed"] = callback

    def get_rpc_tool_schemas(self) -> List[Dict[str, Any]]:
        """Every RPC the schema declares, as `{name, description,
        parameters}` tool definitions."""
        return json.loads(_ffi.schema_rpc_tools(self._info.yaml))

    def get_rpc_tools(self) -> List[Any]:
        """One LiveKit Agents function tool per RPC the schema declares. Calling
        a tool performs the RPC on the robot with the arguments as a JSON
        payload. Needs `livekit-agents`."""
        return _rpc_tools(self._owner, self.identity, self.get_rpc_tool_schemas())


class _Remote(_Peer):
    """`schema` describes this peer: its `meta` and the `rpcs` it offers,
    as a path, yaml text or a dict. It is stored in the room at connect,
    for every other peer to read. Every RPC it declares must be registered
    before `connect`.

    `robot_schema` is the robot this peer expects: with it,
    `find_robot_participant` rejects a robot whose schema differs on the
    wire.

    `action_subscription` picks which actions reach `on_action` and
    `get_action`: `"none"`, `"active"` (what the robot executes) or `"all"`.
    """

    def __init__(
        self,
        *,
        schema: Optional[SchemaSource] = None,
        robot_schema: Optional[SchemaSource] = None,
        e2ee_key: Optional[bytes] = None,
        time_sync_source: Union["TimeSyncSource", str] = "portal",
        action_subscription: Union["ActionSubscription", str] = "none",
        _clock_skew_us: int = 0,
    ) -> None:
        super().__init__(
            schema,
            robot_schema=robot_schema,
            e2ee_key=e2ee_key,
            time_sync_source=time_sync_source,
            action_subscription=action_subscription,
            _clock_skew_us=_clock_skew_us,
        )
        self._schema = (
            None if self._raw_schema is None else ParticipantSchema.parse(self._raw_schema)
        )
        self._robot: Optional[RobotParticipant] = None
        # Weak: Rust holds the dispatcher, so a strong reference back to this
        # peer would keep it, and its connection, alive after it is dropped.
        hook = weakref.WeakMethod(self._on_robot_changed)
        self._dispatcher.robot_hook = lambda robot: (method := hook()) and method(robot)

    def get_schema(self) -> Optional[ParticipantSchema]:
        """This peer's own schema, `None` if it was built without one."""
        return self._schema

    def get_raw_schema(self) -> Optional[str]:
        """This peer's own schema as written, comments included."""
        return self._raw_schema

    def _set_robot(self, info: Optional[_ffi.RobotInfo]) -> Optional[RobotParticipant]:
        robot = None if info is None else RobotParticipant(info, self)
        self._robot = robot
        self._dispatcher.casts = Casts(None if robot is None else robot.get_schema())
        return robot

    def _on_robot_changed(self, info: Optional[_ffi.RobotInfo]) -> None:
        self._dispatcher._fire("robot_changed", self._set_robot(info))

    def get_robot_participant(self) -> Optional[RobotParticipant]:
        """The robot, if it is in the room and its schema has arrived."""
        return self._robot

    async def find_robot_participant(self, timeout: float = 10.0) -> RobotParticipant:
        """Wait for the robot, its schema and the first sync with its clock.

        Raises `PortalError.NoRobot` after `timeout` seconds (a robot on
        another protocol version counts as absent), and
        `PortalError.RobotRejected` if its schema cannot be used, for
        example because it differs from the `schema` given here."""
        info = await self._inner.find_robot(int(timeout * 1000))
        # The change callback may not have run yet on its own thread.
        robot = self._robot
        if robot is None or robot.schema_name != info.schema_name:
            robot = self._set_robot(info)
        return robot  # type: ignore[return-value]

    def on_robot_changed(self, callback: Callable[[Optional[RobotParticipant]], Any]) -> None:
        """Fire when the robot's schema arrives or changes, and when the
        robot leaves (`None`)."""
        self._dispatcher.callbacks["robot_changed"] = callback

    def get_views(self) -> List[View]:
        """The views observations are built for: the robot's, with this
        peer's own added or replacing them."""
        return [View(v.name, v.rate, list(v.include), v.tick) for v in self._inner.get_views()]

    def add_view(
        self, name: str, rate: float, include: List[str], *, tick: Optional[str] = None
    ) -> None:
        """Add a view of this peer's own, replacing one of the same name.
        `tick` names the entry of `include` that times the observations: by
        default the first state group, or the first camera.

        Raises `NoRobot` before `find_robot_participant`, and `InvalidView`
        if the view does not fit the robot's schema."""
        self._inner.add_view(_ffi.View(name=name, rate=float(rate), include=list(include), tick=tick))

    def remove_view(self, name: str) -> None:
        self._inner.remove_view(name)

    def get_observation(self, view: Optional[str] = None) -> Optional[Observation]:
        """The latest observation of a view. Without a name, the first
        view: the default one, unless the robot's schema declares views."""
        raw = self._inner.get_observation(view)
        return None if raw is None else self._dispatcher.wrap_observation(raw)

    def on_observation(
        self, callback: Callable[[Observation], Any], *, view: Optional[str] = None
    ) -> None:
        if view is None:
            self._dispatcher.callbacks["observation"] = callback
        else:
            self._dispatcher.view_callbacks[view] = callback

    def on_observation_dropped(self, callback: Callable[[ObservationDrop], Any]) -> None:
        """Fire when a view skips a tick because a group or camera set to
        `stall_behavior: drop` was older than its `max_age`."""
        self._dispatcher.callbacks["observation_dropped"] = callback

    def get_state(self, group: str) -> Optional[State]:
        raw = self._inner.get_state(group)
        return None if raw is None else self._dispatcher.wrap_state(raw)

    def on_state(self, callback: Callable[[State], Any]) -> None:
        self._dispatcher.callbacks["state"] = callback
        self._inner.set_raw_state(True)

    def get_action(self, group: Optional[str] = None) -> Union[Optional[Action], Dict[str, Action]]:
        """The latest action of `group`, or of every group as a dict."""
        wrap = self._dispatcher.wrap_action
        actions = self._inner.get_actions()
        if group is None:
            return {name: wrap(a) for name, a in actions.items()}
        return wrap(actions[group]) if group in actions else None

    def on_action(self, callback: Callable[[Action], Any]) -> None:
        self._dispatcher.callbacks["action"] = callback

    def get_video_frame(self, track_name: str) -> Optional[VideoFrameData]:
        return self._inner.get_video_frame(track_name)

    def on_video_frame(
        self, track_name: str, callback: Callable[[str, VideoFrameData], Any]
    ) -> None:
        self._dispatcher.video_callbacks[track_name] = callback
        self._inner.watch_video(track_name)


class Operator(_Remote):
    _role = Role.OPERATOR

    def send_action(
        self,
        values: Mapping[str, Any],
        *,
        group: Optional[str] = None,
        timestamp_us: Optional[int] = None,
        in_reply_to_ts_us: Optional[int] = None,
    ) -> None:
        """`values` may span several groups: each group whose fields are all
        there is sent, at most at its declared `rate`.

        With `in_reply_to_ts_us=obs.timestamp_us` the robot measures policy
        latency, and the action is spaced by the observation's timestamp, so
        one answer per observation always goes out."""
        values = check(values, self._dispatcher.casts.action)
        self._inner.send_action(values, group, timestamp_us, in_reply_to_ts_us)


class Observer(_Remote):
    """Sees everything in the room and never drives. Use it to record, or to
    hand control between operators with `set_active_operator`."""

    _role = Role.OBSERVER

    def __init__(self, **kwargs: Any) -> None:
        super().__init__(**kwargs)
        self._recorder: Optional[Recorder] = None

    async def disconnect(self) -> None:
        """Disconnect, then finish any recording: queued records are written
        and the sink is closed."""
        try:
            await super().disconnect()
        finally:
            await asyncio.to_thread(self.stop_recording)

    def close(self) -> None:
        self.stop_recording()

    def record_to(
        self,
        sink: Sink,
        *,
        max_queued_frames: int = 64,
        metrics_interval_s: Optional[float] = 1.0,
    ) -> None:
        """Write everything this observer hears to `sink`, plus `get_metrics()`
        every `metrics_interval_s` seconds (`None` turns that off).

        The robot must have been found first: a recording opens with its
        schema. Raises what `sink.open` raises. Past `max_queued_frames`
        waiting frames, new frames are dropped and counted in
        `get_metrics().observer.frames_dropped`; nothing else is dropped. A
        write that raises is logged and skipped."""
        if self._recorder is not None:
            raise RuntimeError("already recording; call stop_recording() first")
        robot = self._robot
        if robot is None:
            raise RuntimeError(
                "no robot yet: await find_robot_participant() before record_to()"
            )
        dispatcher = self._dispatcher
        recorder = Recorder(
            sink,
            _Converters(
                state=dispatcher.wrap_state,
                action=dispatcher.wrap_action,
                telemetry=dispatcher.wrap_telemetry,
                keypoint=_wrap_keypoint,
                metrics=self.get_metrics,
            ),
            max_queued_frames=max_queued_frames,
            metrics_interval_s=metrics_interval_s,
        )
        schema = robot.get_schema()
        recorder.start(
            SessionInfo(
                session=self._inner.room_name() or "portal",
                identity=self.identity,
                schema=schema,
                raw_schema=robot.get_raw_schema(),
                time_sync_source=self._time_sync_source,
                started_at_us=self.get_time_us(),
                get_time_us=self.get_time_us,
            )
        )
        self._recorder = recorder
        dispatcher.tap = recorder.enqueue
        self._inner.set_raw_state(True)
        for track in schema.videos:
            self._inner.watch_video(track)

    def stop_recording(self) -> None:
        """Stop feeding the sink, write what is already queued, and close it.
        Blocks until the writer thread is done. A no-op when not recording."""
        recorder = self._recorder
        if recorder is None:
            return
        self._dispatcher.tap = None
        self._recorder = None
        recorder.stop()

    def get_metrics(self) -> PortalMetrics:
        """Portal metrics plus `.observer`, the recording counters."""
        m = super().get_metrics()
        recorder = self._recorder
        m.observer = recorder.get_metrics() if recorder is not None else ObserverMetrics()
        return m


from ._code_environment import CodeEnvironment, Output, RunResult  # noqa: E402

__all__ = [
    "CodeEnvironment",
    "Output",
    "RunResult",
    "PROTOCOL_VERSION",
    "Role",
    "Source",
    "ActionSubscription",
    "TimeSyncSource",
    "TypedScalar",
    "Robot",
    "Operator",
    "Observer",
    "RobotParticipant",
    "Participant",
    "RobotSchema",
    "ParticipantSchema",
    "Group",
    "Field",
    "Video",
    "View",
    "Rpc",
    "Observation",
    "ObservationDrop",
    "GroupSample",
    "Action",
    "State",
    "Telemetry",
    "Keypoint",
    "VideoFrameData",
    "PortalMetrics",
    "SyncMetrics",
    "TransportMetrics",
    "RttMetrics",
    "TimeSyncMetrics",
    "PolicyMetrics",
    "PortalError",
    "RpcInvocationData",
    "RpcError",
    "frame_bytes_to_numpy_rgb",
]
