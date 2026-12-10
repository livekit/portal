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
import inspect
import json
import numbers
import threading
import traceback
import weakref
from dataclasses import dataclass
from typing import Any, Awaitable, Callable, Dict, List, Mapping, Optional, Set, TypeVar, Union

import numpy as np

from . import livekit_portal_ffi as _ffi
from . import _rpc
from ._rpc import RpcInvocationData
from ._frame import VideoFrameData, _array_bytes, frame_bytes_to_numpy_rgb
from ._recording import (
    DEFAULT_MAX_QUEUED_FRAMES,
    DEFAULT_METRICS_INTERVAL_S,
    ObserverMetrics,
    Recorder,
    SessionInfo,
    Sink,
)
from ._schema import (
    Field,
    Group,
    ParticipantSchema,
    RobotSchema,
    Rpc,
    SchemaSource,
    TypedValue,
    Video,
    View,
    schema_text,
)

Role = _ffi.Role
Source = _ffi.Source
ActionSubscription = _ffi.ActionSubscription
TimeSyncSource = _ffi.TimeSyncSource
PortalMetrics = _ffi.PortalMetrics
SyncMetrics = _ffi.SyncMetrics
TransportMetrics = _ffi.TransportMetrics
RttMetrics = _ffi.RttMetrics
TimeSyncMetrics = _ffi.TimeSyncMetrics
PolicyMetrics = _ffi.PolicyMetrics
PortalError = _ffi.PortalError


_CONSTANTS = _ffi.constants()


class RpcError(_ffi.RpcError):
    """Raise it in an RPC to answer the caller with `code` and `message`.
    A call answered with an error raises it too."""

    NOT_AUTHORIZED = _CONSTANTS.rpc_not_authorized
    """For a caller that may not call, such as one that is not the active
    operator."""

    def __init__(self, code: int, message: str, data: Optional[str] = None) -> None:
        super().__init__(code, message)
        self.code = code
        self.message = message
        self.data = data

    def __str__(self) -> str:
        return f"rpc error {self.code}: {self.message}"

PROTOCOL_VERSION = _CONSTANTS.protocol_version


@dataclass(frozen=True, slots=True)
class GroupSample:
    values: Dict[str, TypedValue]
    timestamp_us: int
    """The sample's own timestamp, at or before the observation's."""
    source: "Source"
    """`LIVE`, `HELD` (older than `max_age`, kept by `stall_behavior: hold`)
    or `OMITTED` (zeros, `stall_behavior: omit`)."""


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
    def state(self) -> Dict[str, TypedValue]:
        """Every field of every group in one dict. Field names are unique
        across groups."""
        return {name: v for group in self.groups.values() for name, v in group.values.items()}


@dataclass(frozen=True, slots=True)
class Action:
    group: str
    values: Dict[str, TypedValue]
    timestamp_us: int
    sender: str
    active: bool
    """Whether `sender` was the active operator when it arrived. `False`
    marks an action the robot ignored, seen only with
    `action_subscription="all"`."""
    in_reply_to_ts_us: Optional[int] = None
    """Timestamp of the observation this action answers, if any."""


@dataclass(frozen=True, slots=True)
class State:
    group: str
    values: Dict[str, TypedValue]
    timestamp_us: int


@dataclass(frozen=True, slots=True)
class Telemetry:
    """A telemetry sample from any peer. Never part of an observation."""

    values: Dict[str, TypedValue]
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


def _from_ffi(values: List[_ffi.FieldValue]) -> Dict[str, TypedValue]:
    """In schema order."""
    return {f.name: f.value.v for f in values}


def _wrap_action(a: _ffi.Action) -> Action:
    return Action(a.group, _from_ffi(a.values), a.timestamp_us, a.sender, a.active, a.in_reply_to_ts_us)


def _wrap_state(s: _ffi.State) -> State:
    return State(s.group, _from_ffi(s.values), s.timestamp_us)


def _wrap_telemetry(t: _ffi.Telemetry) -> Telemetry:
    return Telemetry(_from_ffi(t.values), t.timestamp_us, t.sender)


def _wrap_keypoint(k: _ffi.Keypoint) -> Keypoint:
    return Keypoint(k.kind, json.loads(k.payload_json), k.timestamp_us, k.sender)


def _wrap_observation(o: _ffi.Observation) -> Observation:
    groups = {name: GroupSample(_from_ffi(g.values), g.timestamp_us, g.source) for name, g in o.groups.items()}
    frames = {name: VideoFrameData._wrap(f) for name, f in o.frames.items()}
    return Observation(o.view, o.timestamp_us, groups, frames)


def _wrap_actions(raw: Dict[str, _ffi.Action]) -> Dict[str, Action]:
    return {group: _wrap_action(a) for group, a in raw.items()}


# What the dispatcher and the recorder build from each kind of FFI record.
_WRAP: Dict[str, Callable[[Any], Any]] = {
    "action": _wrap_action,
    "state": _wrap_state,
    "telemetry": _wrap_telemetry,
    "keypoint": _wrap_keypoint,
}


def _to_enum(enum: Any, value: Any) -> Any:
    if isinstance(value, enum):
        return value
    try:
        return enum[str(value).upper()]
    except KeyError:
        names = ", ".join(repr(m.name.lower()) for m in enum)
        raise ValueError(f"{value!r} is not one of {names}") from None


def _to_ffi(values: Mapping[str, Any]) -> Dict[str, _ffi.Value]:
    """Each value as it is, so the core can refuse a bool for a number field
    or a fraction for an integer one."""
    out: Dict[str, _ffi.Value] = {}
    for name, v in values.items():
        if type(v).__name__ in ("bool", "bool_"):
            out[name] = _ffi.Value.BOOL(bool(v))
        elif isinstance(v, numbers.Integral) and -(2**63) <= v < 2**63:
            out[name] = _ffi.Value.INT(int(v))
        else:
            out[name] = _ffi.Value.FLOAT(float(v))
    return out


class _Dispatcher(_ffi.PortalCallbacks):
    """Rust calls these on its own threads. User code never runs there: it
    would stall the receive path, and calling back in could deadlock."""

    def __init__(self) -> None:
        self.loop: Optional[asyncio.AbstractEventLoop] = None
        # Tasks of async callbacks: the loop holds them only weakly.
        self.tasks: Set["asyncio.Future[Any]"] = set()
        self.callbacks: Dict[str, Callable[..., Any]] = {}
        self.view_callbacks: Dict[str, Callable[[Observation], Any]] = {}
        self.video_callbacks: Dict[str, Callable[[str, VideoFrameData], Any]] = {}
        # Recording tap: sees every raw record on the delivering thread.
        self.tap: Optional[Callable[[str, Any], None]] = None
        # Runs first on a robot change, on the delivering thread.
        self.robot_hook: Optional[Callable[[Optional[_ffi.RobotParticipantInfo]], Any]] = None
        # Runs on the loop when the server ends the connection, before the callback.
        self.disconnect_hook: Optional[Callable[[], Any]] = None

    def _schedule(self, cb: Callable[..., Any], *args: Any) -> None:
        loop = self.loop
        if loop is None:
            self._call(cb, *args)
        else:
            loop.call_soon_threadsafe(self._call, cb, *args)

    def _call(self, cb: Callable[..., Any], *args: Any) -> None:
        """A callback that raises, or a coroutine one whose task does, is
        reported and the next one still runs."""
        try:
            result = cb(*args)
        except Exception:  # noqa: BLE001
            traceback.print_exc()
            return
        if inspect.isawaitable(result):
            task = asyncio.ensure_future(result)
            self.tasks.add(task)
            task.add_done_callback(self._task_done)

    def _task_done(self, task: "asyncio.Future[Any]") -> None:
        self.tasks.discard(task)
        if not task.cancelled() and task.exception() is not None:
            traceback.print_exception(task.exception())

    def _fire(self, name: str, *args: Any) -> None:
        cb = self.callbacks.get(name)
        if cb is not None:
            self._schedule(cb, *args)

    def _deliver(self, kind: str, raw: Any) -> None:
        tap = self.tap
        if tap is not None:
            tap(kind, raw)
        cb = self.callbacks.get(kind)
        if cb is not None:
            self._schedule(cb, _WRAP[kind](raw))

    def on_action(self, action: _ffi.Action) -> None:
        self._deliver("action", action)

    def on_state(self, state: _ffi.State) -> None:
        self._deliver("state", state)

    def on_telemetry(self, telemetry: _ffi.Telemetry) -> None:
        self._deliver("telemetry", telemetry)

    def on_keypoint(self, keypoint: _ffi.Keypoint) -> None:
        self._deliver("keypoint", keypoint)

    def on_observation(self, observation: _ffi.Observation) -> None:
        every = self.callbacks.get("observation")
        one = self.view_callbacks.get(observation.view)
        if every is None and one is None:
            return
        wrapped = _wrap_observation(observation)
        for cb in (one, every):
            if cb is not None:
                self._schedule(cb, wrapped)

    def on_video_frame(self, video: str, handle: _ffi.VideoFrame) -> None:
        tap = self.tap
        cb = self.video_callbacks.get(video)
        if tap is None and cb is None:
            return
        frame = VideoFrameData._wrap(handle)
        if tap is not None:
            tap("frame", (video, frame))
        if cb is not None:
            self._schedule(cb, video, frame)

    def on_participants_changed(self, participants: List[_ffi.ParticipantInfo]) -> None:
        self._fire("participants_changed", participants)

    def on_active_operator_changed(self, identity: Optional[str]) -> None:
        self._fire("active_operator_changed", identity)

    def on_robot_changed(self, robot: Optional[_ffi.RobotParticipantInfo]) -> None:
        hook = self.robot_hook
        if hook is not None:
            hook(robot)

    def on_disconnected(self, reason: str) -> None:
        hook = self.disconnect_hook
        if hook is not None:
            self._schedule(hook)
        self._fire("disconnected", reason)


_T = TypeVar("_T")


async def _rpc_errors(call: Awaitable[_T]) -> _T:
    """An error a call is answered with, as `RpcError`."""
    try:
        return await call
    except _ffi.PortalError.Rpc as e:
        raise RpcError(e.code, e.message, e.data) from None


_ffi_loop: Optional[asyncio.AbstractEventLoop] = None
_ffi_loop_lock = threading.Lock()


def _start_ffi_loop() -> None:
    """UniFFI runs an RPC handler on one process-wide loop. This one only
    passes each call on to the loop of the peer it is for."""
    global _ffi_loop
    with _ffi_loop_lock:
        if _ffi_loop is not None:
            return
        loop = asyncio.new_event_loop()
        threading.Thread(target=loop.run_forever, name="livekit-portal-rpc", daemon=True).start()
        _ffi.uniffi_set_default_event_loop(loop)
        _ffi_loop = loop


_RPC_APPLICATION_ERROR = _CONSTANTS.rpc_application_error


def _application_error(message: str) -> _ffi.RpcError:
    return _ffi.RpcError.Error(code=_RPC_APPLICATION_ERROR, message=message, data=None)


class _RpcHandlerAdapter(_ffi.RpcHandler):
    """Calls the function with the payload's arguments and answers with its
    return value as JSON. `RpcError` reaches the caller as raised; anything
    else that goes wrong is an application error."""

    def __init__(self, declared: _rpc.Declared, dispatcher: _Dispatcher) -> None:
        super().__init__()
        self._declared = declared
        self._dispatcher = dispatcher

    async def handle(self, data: _ffi.RpcInvocationData) -> str:
        loop = self._dispatcher.loop
        if loop is None:
            raise _application_error("the peer is not connected")
        answer = asyncio.run_coroutine_threadsafe(self._answer(RpcInvocationData._from_ffi(data)), loop)
        return await asyncio.wrap_future(answer)

    async def _answer(self, data: RpcInvocationData) -> str:
        declared = self._declared
        try:
            kwargs = declared.arguments(data)
        except _rpc.InvalidArguments as e:
            raise _application_error(f"invalid arguments for {declared.name}: {e}") from None
        try:
            result = declared.fn(**kwargs)
            if inspect.isawaitable(result):
                result = await result
        except RpcError as e:
            raise _ffi.RpcError.Error(code=e.code, message=e.message, data=e.data) from e
        except asyncio.CancelledError:
            raise
        except Exception as e:  # noqa: BLE001
            traceback.print_exc()
            raise _application_error(f"handler raised {type(e).__name__}: {e}") from e
        try:
            return _rpc.to_json(result)
        except (TypeError, ValueError) as e:
            raise _application_error(f"{declared.name} returned a value JSON cannot hold: {e}") from None


class _Peer:
    _role: "Role"

    def __init__(
        self,
        robot_schema: Optional[str],
        *,
        meta: Optional[Mapping[str, Any]] = None,
        e2ee_key: Optional[bytes] = None,
        time_sync_source: Union["TimeSyncSource", str] = "portal",
        action_subscription: Union["ActionSubscription", str] = "none",
        _clock_skew_us: int = 0,
    ) -> None:
        self._time_sync_source = _to_enum(TimeSyncSource, time_sync_source)
        options = _ffi.Options(
            e2ee_key=e2ee_key,
            time_sync_source=self._time_sync_source,
            action_subscription=_to_enum(ActionSubscription, action_subscription),
            meta_json=json.dumps({} if meta is None else meta),
            clock_skew_us=_clock_skew_us,
        )
        self._dispatcher = _Dispatcher()
        init = _ffi.PortalInit(role=self._role, robot_schema_yaml=robot_schema, options=options)
        self._inner = _ffi.Portal(init, self._dispatcher)

    async def connect(self, url: str, token: str) -> None:
        """Join the room. The token needs `canUpdateOwnMetadata`: a peer
        announces its role as participant attributes."""
        # Callbacks and RPC handlers run on this loop.
        self._dispatcher.loop = asyncio.get_running_loop()
        _start_ffi_loop()
        await self._inner.connect(url, token)

    async def disconnect(self) -> None:
        await self._inner.disconnect()

    def on_disconnected(self, callback: Callable[[str], Any]) -> None:
        """Fires when the server or the network ends the connection, with
        LiveKit's name for the reason, such as `PARTICIPANT_REMOVED`. The
        peer can `connect` again. `disconnect` does not fire it."""
        self._dispatcher.callbacks["disconnected"] = callback

    @property
    def role(self) -> "Role":
        return self._role

    @property
    def identity(self) -> Optional[str]:
        """`None` until connected."""
        return self._inner.identity()

    @property
    def room_name(self) -> Optional[str]:
        """`None` until connected."""
        return self._inner.room_name()

    def get_time_us(self) -> int:
        """Now, in microseconds on the robot's clock. Before the first sync
        it is local time. After it, it goes backwards only when the robot's
        clock turns out more than 1 s behind, as after a robot restart."""
        return self._inner.get_time_us()

    def is_time_synced(self) -> bool:
        return self._inner.is_time_synced()

    def send_telemetry(self, values: Mapping[str, Any], timestamp_us: Optional[int] = None) -> None:
        """Send the schema's `telemetry:` fields. A field left out carries
        forward its last sent value."""
        self._inner.send_telemetry(_ffi.SendTelemetry(values=_to_ffi(values), timestamp_us=timestamp_us))

    def get_telemetry(self, sender: str) -> Optional[Telemetry]:
        raw = self._inner.get_telemetry(sender)
        return None if raw is None else _wrap_telemetry(raw)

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
        if payload is None:
            payload = {}
        elif not isinstance(payload, dict):
            raise TypeError(f"keypoint payload must be a dict, got {payload.__class__.__name__}")
        keypoint = _ffi.SendKeypoint(kind=type, payload_json=json.dumps(payload), timestamp_us=timestamp_us)
        return list(await self._inner.send_keypoint(keypoint))

    def on_keypoint(self, callback: Callable[[Keypoint], Any]) -> None:
        self._dispatcher.callbacks["keypoint"] = callback

    def get_participants(self) -> List["Participant"]:
        """Every operator and observer in the room, sorted by identity, each
        listed once its schema has arrived. This peer and the robot
        excluded."""
        return [Participant(info, self) for info in self._inner.get_participants()]

    async def find_participant(self, identity: str, timeout: float = 10.0) -> "Participant":
        """Wait for the operator or observer `identity` to join, and for its
        schema. Raises `PortalError.NoParticipant` after `timeout` seconds."""
        info = await self._inner.find_participant(identity, int(timeout * 1000))
        return Participant(info, self)

    def on_participants_changed(self, callback: Callable[[List["Participant"]], Any]) -> None:
        """Fires with `get_participants()` when an operator or observer joins
        (once its schema has arrived), leaves, or comes back with another
        schema."""
        # Weak: Rust holds the dispatcher, so a strong reference back to this
        # peer would keep it, and its connection, alive after it is dropped.
        owner = weakref.ref(self)

        def wrap(infos: List[_ffi.ParticipantInfo]) -> Any:
            peer = owner()
            if peer is not None:
                return callback([Participant(info, peer) for info in infos])

        self._dispatcher.callbacks["participants_changed"] = wrap

    def get_active_operator(self) -> Optional[str]:
        """The operator whose actions the robot executes, if any."""
        return self._inner.get_active_operator()

    async def set_active_operator(self, identity: Optional[str]) -> None:
        """Choose whose actions the robot executes. `None` makes it drop
        every action. On an operator or observer this asks the robot, and
        a refusal raises `RpcError`."""
        await _rpc_errors(self._inner.set_active_operator(identity))

    def on_active_operator_changed(self, callback: Callable[[Optional[str]], Any]) -> None:
        """The active operator is not cleared when it leaves, so the same
        identity resumes control when it comes back."""
        self._dispatcher.callbacks["active_operator_changed"] = callback

    def rpc(
        self,
        fn: Optional[Callable[..., Any]] = None,
        *,
        name: Optional[str] = None,
        description: Optional[str] = None,
        timeout: float = 10.0,
        hidden: bool = False,
    ) -> Any:
        """Declare an RPC, before `connect`: `@peer.rpc` or `@peer.rpc(...)`
        on a `def` or `async def`, run on this peer's asyncio loop.

        Its name is the function's, its description the docstring, and its
        parameters the type hints: `bool`, `int`, `float`, `str`, `list[T]`,
        `dict`, `Optional[T]`, `Literal[...]`, or a dataclass or `TypedDict`
        for an object. `Annotated[T, "text"]` describes one; a default makes
        it optional. A parameter typed `RpcInvocationData` gets the call
        itself. A call's arguments are checked against the hints, and the
        return value is sent back as JSON. `raise RpcError(code, message)`
        answers with that code; a handler checks `call.caller_identity`
        itself to refuse a caller.

        `timeout` is how many seconds a caller waits. The RPC is listed in
        the schema this peer stores, so every other peer and agent can call
        it. A `hidden` one is left out: it still answers a call by name, but
        no peer or agent sees it, so a caller waits the default timeout."""

        def declare(fn: Callable[..., Any]) -> Callable[..., Any]:
            declared = _rpc.Declared.from_function(fn, name, description)
            method = _ffi.RpcMethod(
                name=declared.name,
                description=declared.description,
                params_json=json.dumps(declared.params),
                timeout_ms=max(0, round(timeout * 1000)),
                hidden=hidden,
            )
            self._inner.register_rpc(method, _RpcHandlerAdapter(declared, self._dispatcher))
            return fn

        return declare if fn is None else declare(fn)

    def get_rpcs(self) -> List[Rpc]:
        """The RPCs this peer declared, hidden ones included."""
        return [Rpc(**r) for r in json.loads(self._inner.get_rpcs_json())]

    async def perform_rpc(
        self,
        method: str,
        payload: str = "",
        *,
        destination: Optional[str] = None,
        timeout: Optional[float] = None,
    ) -> str:
        """Call `method` on a peer. Without `destination` the call goes to
        the robot (from an operator or observer) or the active operator
        (from the robot). Without `timeout`, in seconds, it waits the
        timeout the peer declared for `method`. An error the RPC answers
        with raises `RpcError`."""
        timeout_ms = None if timeout is None else max(0, round(timeout * 1000))
        call = _ffi.PerformRpc(method=method, payload=payload, destination=destination, timeout_ms=timeout_ms)
        return await _rpc_errors(self._inner.perform_rpc(call))

    def get_raw_schema(self) -> str:
        """This peer's own schema as Portal stores it: as written, comments
        included, with the RPCs declared so far appended."""
        return self._inner.get_raw_schema()

    def on_action(self, callback: Callable[[Action], Any]) -> None:
        self._dispatcher.callbacks["action"] = callback

    def get_metrics(self) -> PortalMetrics:
        """Since construction."""
        return self._inner.get_metrics()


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
            schema_text(schema),
            e2ee_key=e2ee_key,
            time_sync_source=time_sync_source,
            _clock_skew_us=_clock_skew_us,
        )

    def get_schema(self) -> RobotSchema:
        """With the RPCs declared so far."""
        return RobotSchema._from_json(self._inner.get_schema_json())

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
        self._inner.send_state(_ffi.SendState(values=_to_ffi(values), group=group, timestamp_us=timestamp_us))

    def send_video_frame(
        self,
        video: str,
        frame: Any,
        width: Optional[int] = None,
        height: Optional[int] = None,
        timestamp_us: Optional[int] = None,
    ) -> None:
        """Send one RGB frame of a camera: an `(H, W, 3)` uint8 array, or
        raw bytes with `width` and `height`. Frames beyond the camera's
        declared rate are skipped. `bytes`, `bytearray` and an array over a
        whole one (`np.frombuffer`) are read in place; any other array is
        copied once."""
        if isinstance(frame, np.ndarray):
            if frame.dtype != np.uint8 or frame.ndim != 3 or frame.shape[2] != 3:
                raise ValueError(
                    f"numpy RGB frame must be uint8 with shape (H, W, 3); got {frame.dtype} {frame.shape}"
                )
            h, w, _ = frame.shape
            if width not in (None, w) or height not in (None, h):
                raise ValueError(f"{width}x{height} does not match the array's {w}x{h}")
            rgb = _array_bytes(frame)
        elif isinstance(frame, (bytes, bytearray, memoryview)):
            if width is None or height is None:
                raise ValueError("width and height are required when frame is raw bytes")
            w, h = width, height
            rgb = frame if isinstance(frame, (bytes, bytearray)) else bytes(frame)
            if len(rgb) != w * h * 3:
                raise ValueError(f"raw RGB frame size mismatch: {w}x{h} needs {w * h * 3} bytes, got {len(rgb)}")
        else:
            raise TypeError(f"a frame is bytes or an (H, W, 3) uint8 np.ndarray, not {type(frame).__name__}")
        info = _ffi.SendVideoFrame(video=video, width=w, height=h, timestamp_us=timestamp_us)
        self._inner.send_video_frame(info, rgb)

    def get_action(self, group: str) -> Optional[Action]:
        """The newest action of `group` from the active operator. `None`
        once it is older than its `max_age`: stop."""
        raw = self._inner.get_action(group)
        return None if raw is None else _wrap_action(raw)

    def get_actions(self) -> Dict[str, Action]:
        """The newest action of each group from the active operator. A group
        older than its `max_age` is left out: a missing key means stop."""
        return _wrap_actions(self._inner.get_actions())


class _Callee:
    """A peer whose RPCs can be called: with keyword arguments, or as agent
    tools. Each call waits the RPC's declared `timeout`."""

    def __init__(self, info: Any, owner: "_Peer") -> None:
        self._info = info
        self._owner = owner

    @property
    def identity(self) -> str:
        return self._info.identity

    def get_raw_schema(self) -> str:
        """The schema as Portal stored it: as written, comments included,
        with its RPCs appended. What to hand a model as context."""
        return self._info.yaml

    async def _call(self, method: str, arguments: Dict[str, Any]) -> str:
        """The reply parsed from JSON, as JSON text."""
        call = _ffi.CallPeer(identity=self.identity, method=method, arguments_json=json.dumps(arguments))
        return await _rpc_errors(self._owner._inner.call_peer(call))

    async def call(self, method: str, /, **arguments: Any) -> Any:
        """Call one of its RPCs with keyword arguments; returns the reply
        parsed from JSON. An error the RPC answers with raises
        `RpcError`."""
        return json.loads(await self._call(method, arguments))

    def get_rpc_tool_schemas(self, prefix: str = "") -> List[Dict[str, Any]]:
        """Every RPC it declared, as `{name, description, parameters}` tool
        definitions, each name after `prefix`. Empty if it declared none."""
        return [{**spec, "name": prefix + spec["name"]} for spec in json.loads(self._info.rpc_tools_json)]

    def get_rpc_tools(self, prefix: str = "") -> List[Any]:
        """One LiveKit Agents function tool per RPC it declared, named after
        `prefix`, which keeps two peers' tools apart. Calling a tool calls
        the RPC with its arguments and returns the reply: a string as is,
        anything else as JSON. Needs `livekit-agents`."""
        try:
            from livekit.agents import function_tool
        except ImportError as e:
            raise ImportError(
                "this builds LiveKit Agents tools: install `livekit-agents`, or use "
                "get_rpc_tool_schemas() with another framework"
            ) from e

        def tool(method: str) -> Any:
            async def run(raw_arguments: Dict[str, Any]) -> str:
                reply = await self._call(method, raw_arguments)
                parsed = json.loads(reply)
                return parsed if isinstance(parsed, str) else reply

            return run

        specs = self.get_rpc_tool_schemas(prefix)
        return [function_tool(tool(spec["name"][len(prefix):]), raw_schema=spec) for spec in specs]


class Participant(_Callee):
    """An operator or observer, as any other peer sees it. The robot is a
    `RobotParticipant`."""

    _info: _ffi.ParticipantInfo

    def __repr__(self) -> str:
        return f"Participant({self.identity!r}, {self.role.name.lower()})"

    @property
    def role(self) -> "Role":
        return self._info.role

    def get_schema(self) -> ParticipantSchema:
        """Its `meta` and the RPCs it declared. Empty if its schema could not
        be read."""
        return ParticipantSchema._from_json(self._info.schema_json)


class RobotParticipant(_Callee):
    """The robot, as an operator or observer sees it."""

    _info: _ffi.RobotParticipantInfo
    _schema: Optional[RobotSchema] = None

    def __repr__(self) -> str:
        return f"RobotParticipant({self.identity!r})"

    @property
    def role(self) -> "Role":
        return Role.ROBOT

    def get_schema(self) -> RobotSchema:
        if self._schema is None:
            self._schema = RobotSchema._from_json(self._info.schema_json)
        return self._schema


class _Remote(_Peer):
    """`meta` describes this peer: a dict, stored in the room at connect as
    its schema with the RPCs declared with `@peer.rpc`, for every other peer
    to read. It takes any robot.

    `action_subscription` picks which actions reach `on_action` and
    `get_action`: `"none"`, `"active"` (what the robot executes) or `"all"`.
    """

    def __init__(
        self,
        *,
        meta: Optional[Mapping[str, Any]] = None,
        e2ee_key: Optional[bytes] = None,
        time_sync_source: Union["TimeSyncSource", str] = "portal",
        action_subscription: Union["ActionSubscription", str] = "none",
        _clock_skew_us: int = 0,
    ) -> None:
        super().__init__(
            None,
            meta=meta,
            e2ee_key=e2ee_key,
            time_sync_source=time_sync_source,
            action_subscription=action_subscription,
            _clock_skew_us=_clock_skew_us,
        )
        self._robot: Optional[RobotParticipant] = None
        self._raw_state = False
        # Weak: Rust holds the dispatcher, so a strong reference back to this
        # peer would keep it, and its connection, alive after it is dropped.
        hook = weakref.WeakMethod(self._on_robot_changed)
        self._dispatcher.robot_hook = lambda robot: (method := hook()) and method(robot)

    def get_schema(self) -> ParticipantSchema:
        """This peer's own schema: its `meta` and the RPCs declared so far."""
        return ParticipantSchema._from_json(self._inner.get_schema_json())

    def _set_robot(self, info: Optional[_ffi.RobotParticipantInfo]) -> Optional[RobotParticipant]:
        robot = None if info is None else RobotParticipant(info, self)
        self._robot = robot
        return robot

    def _on_robot_changed(self, info: Optional[_ffi.RobotParticipantInfo]) -> None:
        self._dispatcher._fire("robot_changed", self._set_robot(info))

    def get_robot_participant(self) -> Optional[RobotParticipant]:
        """The robot, if it is in the room and its schema has arrived."""
        return self._robot

    async def find_robot_participant(self, timeout: float = 10.0) -> RobotParticipant:
        """Wait for the robot, its schema and the first sync with its clock.

        After `timeout` seconds raises `PortalError.NoRobot` if no robot
        showed up (one on another protocol version, or whose schema cannot be
        used, counts as absent), and `PortalError.TimeSyncTimeout` if one did
        but its clock never answered."""
        info = await self._inner.find_robot_participant(int(timeout * 1000))
        # The change callback may not have run yet on its own thread.
        robot = self._robot
        if robot is None or robot._info != info:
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
        return None if raw is None else _wrap_observation(raw)

    def on_observation(
        self, callback: Callable[[Observation], Any], *, view: Optional[str] = None
    ) -> None:
        if view is None:
            self._dispatcher.callbacks["observation"] = callback
        else:
            self._dispatcher.view_callbacks[view] = callback
        self._inner.watch_observations()

    def get_state(self, group: str) -> Optional[State]:
        raw = self._inner.get_state(group)
        return None if raw is None else _wrap_state(raw)

    def set_raw_state(self, raw_state: bool) -> None:
        """Receive every state group, not only the groups a view reads."""
        self._inner.set_raw_state(raw_state)
        self._raw_state = raw_state

    def on_state(self, callback: Callable[[State], Any]) -> None:
        """Fires for each state group a view reads, or for every group after
        `set_raw_state(True)`."""
        self._dispatcher.callbacks["state"] = callback

    def get_action(self, group: str) -> Optional[Action]:
        """The latest action of `group`."""
        raw = self._inner.get_action(group)
        return None if raw is None else _wrap_action(raw)

    def get_actions(self) -> Dict[str, Action]:
        """The latest action of every group."""
        return _wrap_actions(self._inner.get_actions())

    def get_video_frame(self, video: str) -> Optional[VideoFrameData]:
        raw = self._inner.get_video_frame(video)
        return None if raw is None else VideoFrameData._wrap(raw)

    def on_video_frame(self, video: str, callback: Callable[[str, VideoFrameData], Any]) -> None:
        self._dispatcher.video_callbacks[video] = callback
        self._inner.watch_video(video)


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
        action = _ffi.SendAction(
            values=_to_ffi(values), group=group, timestamp_us=timestamp_us, in_reply_to_ts_us=in_reply_to_ts_us
        )
        self._inner.send_action(action)


class Observer(_Remote):
    """Sees everything in the room and never drives. Use it to record, or to
    hand control between operators with `set_active_operator`."""

    _role = Role.OBSERVER
    _recorder: Optional[Recorder] = None
    _recorded_videos: List[str] = []

    async def disconnect(self) -> None:
        """Disconnect, then finish any recording: queued records are written
        and the sink is closed. A connection the server ends finishes it
        too."""
        try:
            await super().disconnect()
        finally:
            await asyncio.to_thread(self.stop_recording)

    def record_to(
        self,
        sink: Sink,
        *,
        max_queued_frames: int = DEFAULT_MAX_QUEUED_FRAMES,
        metrics_interval_s: Optional[float] = DEFAULT_METRICS_INTERVAL_S,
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
        recorder = Recorder(
            sink,
            _WRAP,
            self.get_metrics,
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
        self._dispatcher.tap = recorder.enqueue
        # A connection the server ends finishes the recording, as `disconnect` does.
        owner = weakref.ref(self)
        self._dispatcher.disconnect_hook = lambda: (peer := owner()) and asyncio.to_thread(peer.stop_recording)
        # Not `set_raw_state`: `stop_recording` puts back what the user chose.
        self._inner.set_raw_state(True)
        self._recorded_videos = list(schema.videos)
        for video in self._recorded_videos:
            self._inner.watch_video(video)

    def stop_recording(self) -> None:
        """Stop feeding the sink, write what is already queued, and close it.
        Blocks until the writer thread is done. A no-op when not recording."""
        recorder = self._recorder
        if recorder is None:
            return
        self._dispatcher.tap = None
        self._dispatcher.disconnect_hook = None
        self._recorder = None
        self._inner.set_raw_state(self._raw_state)
        for video in self._recorded_videos:
            if video not in self._dispatcher.video_callbacks:
                self._inner.unwatch_video(video)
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
    "TypedValue",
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
