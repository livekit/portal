# API reference

The Python surface of `livekit.portal`: `Robot`, `Operator` and `Observer`.
The [Rust crate](#rust) mirrors it. For a running application, start with the
[quickstart](../01-quickstart.md). For what the terms mean, see
[Concepts](../02-concepts.md).

The usual order of calls:

1. Construct a `Robot`, `Operator` or `Observer`.
1. Register callbacks and declare RPCs.
1. `connect` to a LiveKit room.
1. Operator and observer: `find_robot_participant`.
1. Send and receive.

```bash
pip install livekit-portal      # or: uv add livekit-portal
```

## Construct and connect

```text
Robot(schema, *, e2ee_key=None, time_sync_source="portal")
Operator(*, meta=None, e2ee_key=None, time_sync_source="portal", action_subscription="none")
Observer(*, meta=None, e2ee_key=None, time_sync_source="portal", action_subscription="none")
```

| Argument | Default | Meaning |
|---|---|---|
| `schema` | required | Robot: a path, the yaml text, or a dict of the same shape. Every key is in [Schema](schema.md). |
| `meta` | `None` (empty) | Operator and observer: a free-form dict describing this peer to the others. See [Operators and observers](#operators-and-observers). |
| `e2ee_key` | `None` | Shared-key encryption. See [E2EE](e2ee.md). |
| `time_sync_source` | `"portal"` | Where `get_time_us()` comes from. See [Time sync](#time-sync). |
| `action_subscription` | `"none"` | Operator and observer. See [Action subscription](#action-subscription). |

Enum arguments take the name in any case or the enum member
(`TimeSyncSource.SYSTEM`, `ActionSubscription.ALL`). An invalid schema raises
`PortalError.Schema` at construction.

```text
await peer.connect(url, token)
await peer.disconnect()
peer.on_disconnected(cb)     # cb(reason): the server or the network ended it
peer.identity                # Optional[str], set after connect
peer.room_name               # Optional[str], set after connect
peer.role                    # Role.ROBOT | Role.OPERATOR | Role.OBSERVER
```

- The token needs `can_update_own_metadata=True`: every role sets its
  `lk.portal.role` and `lk.portal.version` attributes on connect.
- `connect` stores the peer's schema in the room, with the RPCs it declared:
  the robot's yaml, or an operator's or observer's `meta`, always, even when
  empty. That needs participant data blobs enabled on the server.
- `on_disconnected` gets LiveKit's name for the reason, such as
  `PARTICIPANT_REMOVED`. The peer is torn down as by `disconnect()`, which
  does not fire it, and can `connect()` again. An observer's recording is
  finished either way.

| Error | When |
|---|---|
| `AlreadyConnected` | `connect` on a connected peer. |
| `Room` | Bad token, missing metadata grant, or data blobs off on the server. |

### Read the schema

```python
schema = robot.get_schema()                  # on the Robot
schema = found.get_schema()                  # on a RobotParticipant

schema.meta["description"]
schema.state["arm"].rate                     # 100.0
schema.state["arm"].fields["joint1"].meta    # {"unit": "rad"}
schema.action["arm"].max_age_ms              # 200.0
schema.videos["front"].codec                 # "h264"
schema.views["policy"].include               # ["arm", "base", "front"]
schema.rpcs["home"].params                   # JSON Schema of its arguments
schema.state_fields()                        # every state field, across groups
schema.action_fields()
```

`get_raw_schema()` returns the yaml as written, comments included, with the
[RPCs declared in code](schema.md#rpcs-declared-in-code) appended.
`RobotSchema.parse(source)` parses without connecting and raises
`PortalError.Schema`.

## Find the robot

Operator and observer.

```text
await op.find_robot_participant(timeout=10.0) -> RobotParticipant
op.get_robot_participant()          # the same, or None while there is no robot
op.on_robot_changed(cb)           # cb(RobotParticipant | None): arrived, changed schema, or left
```

`find_robot_participant` returns once the robot is in the room, its schema is
fetched and the clock has synced once.

| `RobotParticipant` | |
|---|---|
| `identity` | The robot's identity in the room. |
| `get_schema()`, `get_raw_schema()` | The parsed schema, and the yaml text unchanged. |
| `call(method, **arguments)` | Calls one of its RPCs. See [RPC](#rpc). |
| `get_rpc_tools(prefix="")`, `get_rpc_tool_schemas(prefix="")` | See [RPCs as agent tools](#rpcs-as-agent-tools). |

| Error | When |
|---|---|
| `NoRobot` | No robot within `timeout` seconds. A robot on another protocol version, or whose schema cannot be used, is logged, ignored and ends here. |
| `TimeSyncTimeout` | The robot is there, but its clock did not answer within `timeout` seconds. |
| `NotConnected` | Called before `connect`, or the connection ended while waiting. |

A robot that comes back with a different schema is picked up again:
`on_robot_changed` fires and observations restart from its views.

## Send state and video

Robot only.

```text
robot.send_state(values, *, group=None, timestamp_us=None)
robot.send_video_frame(video, frame, width=None, height=None, timestamp_us=None)
```

- `values` is one flat dict and may span several groups. Each group whose
  fields are all present is sent, at most at its declared `rate`, so one call
  per control tick is enough. Calls in between are skipped silently.
- `group=` sends that group only.
- `frame` is a `uint8` `(H, W, 3)` RGB array, or raw RGB24 bytes with `width`
  and `height`. Both dimensions must be even. Frames beyond the camera's
  `rate` are skipped. `bytes`, `bytearray`, and an array over a whole one
  (`np.frombuffer`), are read in place; any other array is copied once.
- `timestamp_us` defaults to `get_time_us()` at the call. Stamp the frame and the
  state of one reading from the same value.

| Error | When |
|---|---|
| `UnknownField`, `UnknownGroup` | A name the schema does not declare. |
| `MissingFields` | A group with only some of its fields. |
| `DtypeMismatch` | A `bool` sent to a numeric field, a number to a `bool` field, or a fraction, `nan` or `inf` to an integer field. `int` is accepted for floats. Received values come back as `bool`, `int` or `float`, in schema order. |
| `UnknownVideo`, `WrongFrameSize`, `InvalidFrameDimensions` | The camera is not in the schema, the buffer is not `width * height * 3`, or a dimension is odd. |
| `ValueError`, `TypeError` | The frame is not a `uint8` `(H, W, 3)` array or bytes with dimensions. |

A value outside its dtype's range is clamped and logged (`saturated`), not
raised. `NaN` becomes `0` in an integer field and `false` in a `bool`.

## Observations and views

Operator and observer. Every callback has a pull accessor that returns the
latest value.

Callbacks run on the asyncio loop that called `connect()`, never on a Portal
thread. A callback that raises is logged and delivery continues. Keep them
short: a slow callback delays the ones queued behind it.

| Callback | Pull | Delivers |
|---|---|---|
| `on_observation(cb, *, view=None)` | `get_observation(view=None)` | `Observation` of that view. Without `view`, the callback gets every view and the accessor the first view. |
| `on_state(cb)` | `get_state(group)` | `State`: every sample of every group, as it arrives. |
| `on_video_frame(video, cb)` | `get_video_frame(video)` | `cb(video, VideoFrameData)`, as it arrives. |

`on_state` and `on_video_frame` are raw streams outside any view. Use
`on_observation` when frames and state must agree. How an observation is built
is in [Synchronization](synchronization.md).

```text
op.get_views() -> list[View]
op.add_view(name, rate, include, *, tick=None)
op.remove_view(name)
```

- `get_views()` is the robot's views plus this peer's own. A schema without
  `views:` has one view, `default`. `views: []` means no observations.
- `add_view` replaces a view of the same name. `tick` names the entry of
  `include` whose samples time the observations: by default the first state
  group, or the first camera.
- `remove_view` only removes a view this peer added. A robot view it replaced
  comes back.
- A peer receives only the state groups its views read, unless
  `set_raw_state(True)` is called or it is recording. `on_state` needs
  `set_raw_state(True)` for groups no view reads.

| Error | When |
|---|---|
| `NoRobot` | `add_view` before `find_robot_participant`. |
| `InvalidView` | An entry of `include` is neither a state group nor a camera, or `tick` is not in `include`. |
| `UnknownView` | `remove_view` of a view this peer did not add. |

If the robot returns with a schema a view no longer fits, the view is removed
and logged. Add it again in `on_robot_changed`.

### Records

| Type | Fields |
|---|---|
| `Observation` | `view`, `timestamp_us`, `groups` (`{name: GroupSample}`), `frames` (`{name: VideoFrameData}`), `state` (every field of every group, flat) |
| `GroupSample` | `values`, `timestamp_us` (the sample's own, `0` if never heard from), `source` |
| `VideoFrameData` | `width`, `height`, `data` (RGB24, read-only `memoryview`), `timestamp_us`, `source` |
| `State` | `group`, `values`, `timestamp_us` |
| `Action` | `group`, `values`, `timestamp_us`, `sender`, `active`, `in_reply_to_ts_us` |
| `Telemetry` | `values`, `timestamp_us`, `sender` |
| `Keypoint` | `type`, `payload`, `timestamp_us`, `sender` |

- `source` is `Source.LIVE`, `Source.HELD` or `Source.OMITTED`, per the
  stream's `stall_behavior`. Outside an observation it is always `LIVE`.
- `values` holds the Python type of each field's dtype: `bool`, `int` or
  `float`.
- A received frame's `data` is a read-only buffer over Portal's memory, not a
  copy. It, and any array over it, keeps that memory alive.
- `frame_bytes_to_numpy_rgb(data, width, height)` turns a frame into an
  `(H, W, 3)` array that views `data` without a copy, read-only for a
  received frame: `.copy()` it to write.

## Actions

```text
op.send_action(values, *, group=None, timestamp_us=None, in_reply_to_ts_us=None)   # Operator
robot.on_action(cb)        # every action from the active operator
robot.get_action(group)    # the group's newest Action, None past its max_age_ms
robot.get_actions()        # {group: Action}, without groups past their max_age_ms
```

- `values` and `group` work as in `send_state`, with the same errors.
  `send_action` raises `NoRobot` before the robot is found.
- Pass the observation's exact `timestamp_us` as `in_reply_to_ts_us`. It fills
  `get_metrics().policy` and spaces the action by the observation it answers, so
  one answer per observation always goes out. Without it, actions are thinned
  to the group's `rate` by their own timestamp.
- The robot drops actions from anyone but the active operator, with no error
  on the sender's side.
- An action older than its group's `max_age_ms` on arrival is dropped. `None`
  from `robot.get_action(group)` means stop.

State and actions are lossy. A command that must arrive goes over [RPC](#rpc).

### Action subscription

Operator and observer. `action_subscription` picks which actions reach
`on_action(cb)`, `get_action(group)` and `get_actions()`.

| Value | Delivers |
|---|---|
| `"none"` (default) | Nothing. |
| `"active"` | The active operator's actions: what the robot runs. |
| `"all"` | Every operator's actions, with `active` telling them apart. |

- `get_action(group)` returns the latest `Action` of that group or `None`.
  `get_actions()` returns every group as a dict.
- An operator's own actions echo back when the subscription would have
  delivered them from anyone else.
- Label rows with `action.sender` and `action.active`, set on arrival.
  Reading `get_active_operator()` in the callback can race a handoff.
- `active` is this peer's view of the pointer. It does not confirm the robot
  executed the action.

## Control

Every role.

```text
peer.get_active_operator() -> Optional[str]
await peer.set_active_operator(identity)     # None clears it
peer.on_active_operator_changed(cb)          # cb(identity | None)
```

- `set_active_operator` returns once the room has the change. An operator or
  observer asks the robot over the reserved `portal.set_active_operator` RPC.
- It can be seeded in the robot's token with the attribute
  `lk.portal.active_operator`.
- The rules (starts unset, survives a disconnect) are in
  [Control handoffs](../03-control-handoffs.md#how-it-works).

| Error | When |
|---|---|
| `NoRobot` | Operator or observer: no robot in the room within 1.5 s. A call made right after `connect` waits that long for the robot. |
| `NotConnected` | Robot: before `connect`. |
| `RpcError` | Code `2003`: the caller is neither an operator nor an observer. |

## Operators and observers

Every role reads the others. An operator or observer describes itself with
`meta`, a free-form dict, and with the RPCs it declares.

```python
policy = Operator(meta={"description": "Pi0 policy, fine-tuned on tabletop pick and place."})

@policy.rpc
async def run_task(prompt: str) -> str:
    """Run the policy on a task until it reports done."""

await policy.connect(url, token)
```

At connect Portal stores `meta` and the RPCs as its schema, shown in
[Schema](schema.md#an-operators-or-observers-schema).

```text
peer.get_participants() -> List[Participant]       # every operator and observer
await peer.find_participant(identity, timeout=10.0) # waits for it and its schema
peer.on_participants_changed(cb)                     # cb(List[Participant])
```

```python
for p in op.get_participants():
    p.identity                 # "policy-v1"
    p.role                     # Role.OPERATOR or Role.OBSERVER
    p.get_schema().meta        # {"description": ...}; .rpcs
    p.get_raw_schema()         # the yaml as stored
    p.get_rpc_tools()          # its RPCs as agent tools, see RPC

policy = await op.find_participant("policy-v1")
await policy.call("run_task", prompt="pick up the cup")
```

- The list is sorted by identity. This peer and the robot are not in it: the
  robot is `get_robot_participant()`.
- A participant is listed once its schema has arrived.
- `on_participants_changed` fires with the new list when one joins, leaves, or
  comes back with another schema.
- `op.get_schema()` and `op.get_raw_schema()` on an operator or observer return
  its own schema.

| Error | When |
|---|---|
| `NoParticipant` | `find_participant`: no such operator or observer within `timeout` seconds. |

## Time sync

Every peer syncs to the robot's clock in the background. It is always on.

```text
peer.get_time_us() -> int             # now on the robot's clock
peer.is_time_synced() -> bool
```

- `find_robot_participant()` returns after the first sync. `connect()` does
  not wait for it. The first sync takes about 150 ms plus a round trip.
- Before the first sync `get_time_us()` is local time. From then on it never
  repeats, and goes backwards only when the robot's clock turns out more than
  1 s behind: a robot that restarted, or whose clock was set back. A smaller
  correction is absorbed gradually.
- `time_sync_source="system"` trusts the host clock, for hosts already synced
  with PTP or GPS. The exchange still runs: a non-zero
  `get_metrics().time_sync.measured_offset_us` shows drift. It is a per-peer
  choice.

The exchange is in the [wire protocol](wire-protocol.md).

## Keypoints

Every role sends and receives. A keypoint is `{type, payload}` that Portal
delivers and records but never interprets.

```text
await peer.send_keypoint(type, payload=None, timestamp_us=None) -> list[str]
peer.on_keypoint(cb)             # cb(Keypoint), the sender included
```

- Returns the observers present. An empty list means no one recorded it.
- `timestamp_us` defaults to `get_time_us()`. A teleoperator passes the timestamp
  of the frame on screen.
- `type` must be a `str` and `payload` a `dict`, else `TypeError`.
- A keypoint must fit one data packet, about 64 KB of JSON on a default
  server. Larger raises `PortalError.Room`.

## Telemetry

Side-channel values declared under `telemetry:` in the schema. Every role
sends, every other role receives.

```text
peer.send_telemetry(values, timestamp_us=None)
peer.on_telemetry(cb)            # cb(Telemetry)
peer.get_telemetry(sender)       # latest from that peer, or None
```

- Never part of an observation, lossy, and never thinned.
- Fields left out carry forward. Until a peer has sent every field once, a
  partial send raises `MissingFields`.
- `get_telemetry` keeps a peer's last sample after it leaves. Check
  `timestamp_us` if age matters. Slots clear on `disconnect()`.
- `NoTelemetrySchema` when the schema declares no telemetry fields, and on an
  operator or observer before the robot's schema has arrived.

## RPC

For commands that need a reply. Every role declares and calls.

```text
@peer.rpc                                     # or @peer.rpc(name=, description=, timeout=10.0, hidden=False)
peer.get_rpcs() -> List[Rpc]                  # what this peer declared, hidden ones included
await participant.call(method, **arguments) -> Any
await peer.perform_rpc(method, payload="", *, destination=None, timeout=None) -> str
```

```python
from dataclasses import dataclass
from typing import Annotated

from livekit.portal import PortalError, RpcError, RpcInvocationData


@robot.rpc
async def move_to(x: float, y: float, speed: Annotated[float, "m/s"] = 0.1) -> str:
    """Move the end effector to (x, y), in metres."""
    if hardware.calibrating:
        raise RpcError(4001, "cannot move while calibrating")
    await hardware.move_to(x, y, speed)
    return "done"


@dataclass
class Pose:
    x: float
    y: float
    yaw: Annotated[float, "rad"] = 0.0


@robot.rpc(timeout=60)
async def follow(path: list[Pose], call: RpcInvocationData) -> int:
    """Drive through each pose in turn. Returns the number reached."""
    if call.caller_identity != robot.get_active_operator():
        raise RpcError(RpcError.NOT_AUTHORIZED, "take control first")
    return await hardware.follow(path)


@robot.rpc
def stop(call: RpcInvocationData) -> None:
    """Stop all motion now."""
    print(f"stopped by {call.caller_identity}")


await robot.connect(url, token)

found = await op.find_robot_participant()
try:
    reply = await found.call("move_to", x=0.2, y=0.1)          # "done"
except RpcError as e:
    print(f"robot refused: {e.code} {e.message}")
```

**Declaring.** `@peer.rpc` works on `Robot`, `Operator` and `Observer`, on a
`def` or an `async def`, before `connect` only: after it,
`PortalError.RpcAfterConnect`. The RPC is added to the schema the peer stores,
so every other peer and agent sees it. See
[RPCs declared in code](schema.md#rpcs-declared-in-code).

| Option | Default | |
|---|---|---|
| `name` | the function's name | Letters, digits, `_` and `-`, at most 64. Unique per peer. A bad one raises `PortalError.InvalidRpc`. |
| `description` | the docstring | What an agent reads. |
| `timeout` | `10.0` | Seconds a caller waits, above 0 and at most 3600: `call()`, the agent tools, the code environment, and `perform_rpc` without `timeout`. |
| `hidden` | `False` | Left out of the stored schema: no peer, `get_raw_schema()`, agent tool or code environment sees it. It still answers a call by name, `perform_rpc` or `call()`, checked against its hints; a caller waits the default 10 s, as it cannot see `timeout`. Its name is unique among hidden and listed RPCs alike. |

**Who may call.** Every peer and agent in the room may call every RPC. A
handler that serves only the active operator checks the caller itself, as
`follow` does above: `RpcError.NOT_AUTHORIZED` is `2003`.

**Parameters** come from the type hints: `bool`, `int`, `float`, `str`,
`list[T]`, `dict`, `Optional[T]`, `Literal[...]`, and a dataclass or
`TypedDict` for a nested object. A default makes a parameter optional.
`Annotated[T, "text"]` describes one. A parameter typed `RpcInvocationData`
gets the call itself (`caller_identity`, `payload`, `request_id`,
`response_timeout` in seconds) and is not an argument. Anything else, a missing hint,
`*args` or `**kwargs` raise `TypeError` at the decorator:
``move_to: parameter `frame` has a type an RPC cannot take: Frame``.

**A call.** The payload is a JSON object of the arguments. Portal checks it
against the hints, builds dataclasses from their objects, and calls the
function with keyword arguments. A payload that does not fit is answered with
code `1500`: ``invalid arguments for move_to: `x` must be a number``. An
integer is accepted for a `float`, a `bool` is not a number, and `null` is
accepted only for an `Optional`.

**The reply** is the return value as JSON: `None` is `null`, and numpy values
and dataclasses are converted. `call()` parses it back. A value JSON cannot
hold is answered with code `1500`.

**Errors.** `raise RpcError(code, message, data=None)` answers with that code.
Any other exception answers with code `1500` and the message
`handler raised <type>: <text>`. The caller gets the same `RpcError`, with
`code`, `message` and `data`. Codes 1001 to 1999 belong to the LiveKit SDK.

**Raw calls.** `perform_rpc` sends a string and returns the reply text as
sent. An operator or observer calls the robot by default, the robot the active
operator, otherwise the one other Portal peer, else `NoPeer` or
`AmbiguousPeer`: pass `destination`. Without `timeout`, in seconds, it waits
the timeout the destination declared for the method. An error the call is
answered with raises `RpcError`.

**Limits**, from the LiveKit SDK: `RpcError.message` 256 bytes and
`RpcError.data` 15 KB. Payloads between Portal peers have no 15 KB cap. To a
peer on the legacy RPC transport, a request over 15 KB fails with code `1402`
and a response with `1504`.

### RPCs as agent tools

Every RPC a peer declares, unless hidden, is a tool an LLM can call.

```python
found = await op.find_robot_participant()

tools = found.get_rpc_tools(prefix="robot_")           # LiveKit Agents function tools
specs = found.get_rpc_tool_schemas()                   # [{"name", "description", "parameters"}]
agent = Agent(instructions="...", tools=tools + policy.get_rpc_tools(prefix="policy_"))
```

- `get_rpc_tools()` needs `livekit-agents` installed. Calling a tool calls the
  RPC with the tool's arguments and waits its `timeout`. The tool's result is
  the reply: a string as is, anything else as JSON.
- `prefix` goes before each tool's name, to keep two peers' tools apart, such
  as a robot's `stop` and a policy's. The call goes to the RPC's own name.
- To keep an RPC from an agent, pass the agent a subset of the tools.
- The peer that built the tools makes the calls, so `caller_identity` is that
  peer.

## Code environment

A process an agent writes Python in to control the robot. It joins the room as
an operator.

```python
from livekit.portal import CodeEnvironment

env = CodeEnvironment(tools=[detect], context=["notes/table-layout.md"])
await env.connect(url, token)

agent = Agent(instructions=env.get_system_prompt(), tools=env.get_tools())   # LiveKit Agents

env.get_tool_schemas()                         # any other framework
result = await env.run_code("print(operator.get_active_operator())")
result.outputs                                 # [Output(type="text", value="None")]
result.running                                 # False

await env.disconnect()
```

| Agent tool | Returns |
|---|---|
| `get_robot_schema()` | The robot's yaml, as written. |
| `run_code(code)` | `{outputs, running}` once the code ends, or after 2 s with `running: true`. One run at a time. With `get_tools()`, a run still going frees the agent, and its later outputs come back as the tool's result when it ends. |
| `get_outputs(wait_s=30)` | What a run that is still going has pushed since the last read. Each output goes to one reader. |
| `interrupt()` | Stops the run, and any task a run started that is still going. Variables are kept. |

With `get_tools()`, a call puts the run's outputs into the agent's chat as one user
message, in order, camera frames as images, and returns how many and whether the run goes
on. `call_tool()` returns them as `Output`.

| In the code | |
|---|---|
| `operator` | A connected `Operator`. |
| `robot` | One async method per RPC the robot declares: `await robot.home()`. It waits the RPC's `timeout` and returns the reply, parsed from JSON. |
| `operators` | The other operators by identity, each with its declared RPCs. |
| `send_output(value, name=None)` | Pushes text, JSON, a camera frame or an observation into `outputs`. |
| `tools=` | Each function, under its own name. |

- State persists between runs, and top-level `await` works.
- The agent sees only what the code prints or passes to `send_output`, and the
  traceback of an uncaught error.
- One read returns at most 1000 outputs, 32 images and a million characters.
  The rest is dropped, and the read ends with a line saying how many.
- `context` is text or text files. It goes into `get_system_prompt()`.
- `action_subscription`, `e2ee_key` and `time_sync_source` are passed to its
  `Operator`. `find_timeout` is how many seconds `connect` waits for the robot.
- Not a sandbox. The code runs with the permissions of the user who started
  it and holds an operator's token.
- When a run is interrupted or the process dies, actions stop and each action
  group's `max_age_ms` stops the robot. A motion started by an RPC continues.

## Recording

Observer only.

```text
obs.record_to(sink, *, max_queued_frames=64, metrics_interval_s=1.0)
obs.stop_recording()             # writes what is queued, then closes the sink
```

```python
from livekit.portal.recording import RrdSink

await obs.find_robot_participant()
obs.record_to(RrdSink("data/sessions", jpeg_quality=95))   # 0 stores frames uncompressed
```

- Find the robot first: a recording opens with its schema. `record_to` raises
  `RuntimeError` before that, and when already recording.
- It records every state sample, every frame of every camera, keypoints,
  telemetry and a `get_metrics()` snapshot every `metrics_interval_s` seconds
  (`None` turns that off). Actions follow the observer's
  [action subscription](#action-subscription).
- The sink runs on its own writer thread. Past `max_queued_frames` waiting
  frames, new frames are dropped and counted. Nothing else is dropped.
- `record_to` raises what `sink.open` raises. A write that raises is logged
  once per kind and skipped.
- `record_to` receives every state group and camera while it records;
  `stop_recording` puts back what this peer asked for before.

A sink implements `livekit.portal.recording.Sink`. Writing one, the archive
layout and dataset conversion are in [Recording](../04-recording.md).

## Metrics

```text
peer.get_metrics() -> PortalMetrics      # a snapshot
```

Counters are cumulative since construction. Durations are
microseconds. Percentiles come from a rolling 256-sample window and are `None`
until the first sample.

Watch these four first:

| Metric | Healthy | A bad value means |
|---|---|---|
| `sync.observations_dropped` | flat | A stream set to `drop` is older than its `max_age_ms`. |
| `sync.observations_emitted` | rising at the view rates | Flat while state arrives: a view never completes. |
| `rtt.rtt_us_p95` | stable | Spikes are the network. |
| `policy.e2e_us_p95` | under the control budget | This bounds the control loop. |

### `sync`

Operator and observer, summed over this peer's views.

| Field | Meaning |
|---|---|
| `observations_emitted` | Observations handed to callbacks. |
| `held_observations_emitted` | Those holding at least one sample past its `max_age_ms`. The stall detector under `stall_behavior: hold`. |
| `observations_dropped` | Ticks skipped: a stale stream set to `drop`, one set to `hold` with nothing to hold yet, or one set to `omit` with no frame or declared size for a placeholder. |
| `frames_omitted` | Per camera: placeholder frames delivered under `omit`. |
| `frames_evicted` | Per camera: frames let go while views still waited on them, past the 128 MiB a camera may hold. Logged as `[sync-evicted]`. |
| `streams_restarted` | Streams that went back in time by over a second and started over. Logged as `[sync-restart]`. |
| `sample_age_us_p50`, `sample_age_us_p95` | Age of the oldest live sample in an observation, relative to the observation's timestamp. A p95 near a stream's `max_age_ms` means jitter will start dropping. |

### `transport`

Every role. Per-camera fields are dicts keyed by camera name.

| Field | Meaning |
|---|---|
| `frames_sent`, `frames_received` | Per camera. Frames skipped by rate thinning are not counted. |
| `states_sent`, `states_received` | State group samples. One `send_state` covering two groups adds two. |
| `actions_sent`, `actions_received` | Action group samples. |
| `actions_dropped_stale` | Robot: actions older than their group's `max_age_ms` on arrival. |
| `telemetry_sent`, `telemetry_received` | Telemetry samples. |
| `frame_jitter_us`, `state_jitter_us`, `action_jitter_us` | RFC 3550 inter-arrival jitter, an EWMA with alpha 1/16. Per camera; for state, the largest over groups; for actions, the largest over senders and groups. |

Compare `received` on one side with `sent` on the other. Close means the
transport is fine and the cause is rates or `max_age_ms`. Far apart means loss
before sync.

### `rtt`

Every role except the robot, which answers pings and never sends them.

| Field | Meaning |
|---|---|
| `rtt_us_last`, `rtt_us_mean`, `rtt_us_p95` | Network round trip to the robot. Not the control-loop latency. |
| `pings_sent`, `pongs_received` | Pings climbing with pongs flat: the robot is gone or not answering. |

### `time_sync`

Every role. On the robot it reads synced with a zero offset.

| Field | Meaning |
|---|---|
| `source` | `TimeSyncSource.PORTAL` or `SYSTEM`. |
| `synced` | Whether `get_time_us()` is on the robot's clock. Always `True` in `SYSTEM` mode. |
| `offset_us` | Robot clock minus local clock, as applied. |
| `uncertainty_us` | Half the round trip of the sample the offset came from. `None` until synced, and in `SYSTEM` mode. |
| `measured_offset_us` | The latest measured offset, applied or not. |
| `resyncs` | Times 30 agreeing samples moved the timeline by more than 1 s. |
| `samples_rejected` | Samples ignored for implying a jump of more than 1 s. |

### `policy`

Filled on the side that receives correlated actions, normally the robot.

| Field | Meaning |
|---|---|
| `e2e_us_p50`, `e2e_us_p95` | From the observation's timestamp to the arrival of the action answering it: both network hops, the view's wait and inference. |
| `correlated_received` | Actions that carried `in_reply_to_ts_us`. |

All three stay empty unless the operator passes `in_reply_to_ts_us`.

### `observer`

`Observer` only, per recording.

| Field | Meaning |
|---|---|
| `recording` | Whether a sink is being fed. |
| `frames_written` | Frames handed to the sink. |
| `frames_dropped` | Frames dropped because the sink fell behind. |
| `queued` | Records waiting for the writer thread. |

Logs name the cause of a drop, throttled. Counters give the totals. The log
tags are in [Troubleshooting](../06-troubleshooting.md).

## Errors

`PortalError` variants. Each carries a `message`.

| Variant | Raised when |
|---|---|
| `AlreadyConnected` | `connect` on a connected peer. |
| `NotConnected` | A send, `perform_rpc`, `send_keypoint` or the robot's `set_active_operator` while not connected. `find_robot_participant` and `find_participant` before `connect`, or when the connection ends while they wait. |
| `Room` | Connecting or a transport call failed. Carries the server's message. |
| `NoRobot` | No robot in the room, or its schema has not arrived. |
| `Schema` | The schema is not valid. The message says what and where. |
| `SchemaFile` | Rust `Robot::from_file`: the file cannot be read. Python raises `OSError` from `open`. |
| `NoParticipant` | `find_participant` timed out. |
| `RpcAfterConnect` | `@peer.rpc` or `register_rpc` after `connect`. |
| `InvalidRpc` | An RPC name that is not letters, digits, `_` and `-`, at most 64, or declared twice; a `timeout` not above 0 or over 3600 s. |
| `NoTelemetrySchema` | `send_telemetry` with no telemetry fields in the schema. |
| `UnknownGroup`, `UnknownField` | A group or field name the schema does not declare. |
| `MissingFields` | A sent group lacks some of its fields. |
| `DtypeMismatch` | A sent value's type disagrees with the declared dtype. |
| `UnknownView`, `InvalidView` | `remove_view` of a view this peer did not add, or `add_view` of one that does not fit the schema. |
| `UnknownVideo`, `WrongFrameSize`, `InvalidFrameDimensions` | A bad `send_video_frame`. |
| `NoPeer`, `AmbiguousPeer` | `perform_rpc` without `destination` and no single peer to default to. |
| `Rpc` | A call answered with an error, or failed in transport, with `code`, `message` and `data`. Python raises it as `RpcError`. |
| `InvalidKeypoint` | A keypoint payload is not a JSON object. Python raises `TypeError` first. |
| `TimeSyncTimeout` | No clock sync with the robot in time. |
| `WrongRole` | Rust and FFI only. The Python classes do not have the methods a role cannot call. |

## Rust

```toml
[dependencies]
livekit-portal = { path = "path/to/portal/livekit-portal" }
```

```rust
use std::time::Duration;
use livekit_portal::{Operator, Options, PerformRpc, Robot, SendAction, Values};

let robot = Robot::from_file("portal.yaml", Options::default())?;
robot.connect(&url, &robot_token).await?;
let state: Values = [("j1".to_string(), 0.1f32.into())].into();
robot.send_state(&state)?;                       // or SendState { values, group, timestamp_us }

let op = Operator::new(Options::default())?;
op.on_disconnected(|reason| eprintln!("disconnected: {reason}"));
op.connect(&url, &operator_token).await?;
let found = op.find_robot_participant(Duration::from_secs(10)).await?;
let obs = op.get_observation(Some("policy"));
let action: Values = [("j1".to_string(), 0.2f32.into())].into();
op.send_action(SendAction {
    values: &action,
    group: None,
    timestamp_us: None,
    in_reply_to_ts_us: obs.map(|o| o.timestamp_us),
})?;
let reply = op.perform_rpc(PerformRpc { method: "home", ..Default::default() }).await?;
```

Method names match Python. A method with more than one input takes one
argument struct; a `&Values` converts into `SendState`, `SendAction` and
`SendTelemetry`. The differences:

| Python | Rust |
|---|---|
| `Robot(schema)` | `Robot::new(yaml, options)`, `Robot::from_file(path, options)` |
| `Operator(meta={...})` | `Operator::new(Options { meta, ..Options::default() })`, `meta` a `Meta` (a JSON map) |
| Keyword arguments | `Options { e2ee_key, time_sync_source, action_subscription, .. }` |
| `send_state`, `send_action`, `send_telemetry` | `SendState`, `SendAction`, `SendTelemetry` |
| `send_video_frame(video, frame, ...)` | `send_video_frame(SendVideoFrame { video, rgb, width, height, timestamp_us })` |
| `send_keypoint(type, payload)` | `send_keypoint(SendKeypoint { kind, payload, timestamp_us })` |
| `perform_rpc(method, payload, destination=, timeout=)` | `perform_rpc(PerformRpc { method, payload, destination, timeout })` |
| Timeouts in seconds | `Duration` |
| `get_action(group)`, `get_actions()` | The same, as `Arc<Action>` |
| `@peer.rpc` | `peer.register_rpc(RpcMethod { name, description, params, timeout, hidden, handler })`. `params` is the JSON Schema; the handler gets `RpcInvocationData` with the raw JSON payload. |
| `participant.call(method, **arguments)` | `participant.call(method, serde_json::json!({ .. }))`, returning a `serde_json::Value`. |
| `get_rpc_tool_schemas(prefix="")` | `get_rpc_tool_schemas(prefix)`, a `Vec<serde_json::Value>`. |
| `add_view(name, rate, include, tick=...)` | `add_view(View { name, rate, include, tick })` |
| `on_video_frame(video, cb)`, `cb(video, frame)` | `on_video_frame(video, cb)`, `cb(&frame)`; `off_video_frame(video)` removes it |
| `frame.data` | `frame.data`, a `Bytes` |
| `bool`, `int`, `float` values | `TypedValue`, in a `Values` map (an `IndexMap`, in schema order). `TypedValue::F64` goes into any numeric field, whole for an integer one. |
| `RpcError` | `PortalError::Rpc(RpcError { code, message, data })` |
| `record_to`, `get_rpc_tools`, the code environment | Python only |

`as_of` applies the [sync rules](synchronization.md#recordings) to recorded
timestamps.

| Crate | Holds |
|---|---|
| `livekit-portal-wire` | The wire format: schema parser, packed encoding, names. |
| `livekit-portal-core` | The protocol, with no I/O: sync, clock, roster. |
| `livekit-portal` | `Robot`, `Operator`, `Observer` over the LiveKit Rust SDK. |
| `livekit-portal-ffi` | UniFFI bindings behind the Python package. |
| `js/wasm` | The core compiled to WebAssembly, behind the browser package. |

## JS

The browser package in [`js/`](../../js) has the same methods in camelCase,
with options objects and timeouts in milliseconds. Setup, errors and limits are
in its [README](../../js/README.md). Browser peers cannot connect yet.

| Python | JS |
|---|---|
| `@peer.rpc` | `await peer.registerRpc({ name, description, params, timeoutMs, hidden, handler })`, before `connect`. `params` is the JSON Schema, written by hand. The handler gets `RpcInvocationData` with the raw JSON payload and returns the reply text: JSON, for `call()`. |
| `participant.call(method, **arguments)` | `participant.call(method, args)`, resolving to the parsed reply. |
| `perform_rpc(method, payload, destination=, timeout=)` | `performRpc(method, payload, { destination, timeoutMs })` |
| `add_view(name, rate, include, tick=)` | `addView({ name, rate, include, tick })` |
| `on_video_frame(video, cb)`, `cb(video, frame)` | `onVideoFrame(video, cb)`, `cb(frame)` |
| `PortalError.NoRobot`, `RpcError` | `PortalError` with `kind` `'NoRobot'`, or `'Rpc'` with `code` and `data` |
| `record_to`, `send_video_frame` on a robot | Not in the browser. |
