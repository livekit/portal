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
Operator(*, schema=None, robot_schema=None, e2ee_key=None, time_sync_source="portal", action_subscription="none")
Observer(*, schema=None, robot_schema=None, e2ee_key=None, time_sync_source="portal", action_subscription="none")
```

| Argument | Default | Meaning |
|---|---|---|
| `schema` | required on `Robot` | The schema describing this peer: a path, the yaml text, or a dict of the same shape. Every key is in [Schema](schema.md). An operator's or observer's holds `meta` only, see [Operators and observers](#operators-and-observers). |
| `robot_schema` | `None` | Operator and observer: the robot this peer expects, see [Find the robot](#find-the-robot). |
| `e2ee_key` | `None` | Shared-key encryption. See [E2EE](e2ee.md). |
| `time_sync_source` | `"portal"` | Where `get_time_us()` comes from. See [Time sync](#time-sync). |
| `action_subscription` | `"none"` | Operator and observer. See [Action subscription](#action-subscription). |

Enum arguments take the name in any case or the enum member
(`TimeSyncSource.SYSTEM`, `ActionSubscription.ALL`). An invalid schema raises
`PortalError.Schema` at construction.

```text
await peer.connect(url, token)
await peer.disconnect()
peer.identity        # Optional[str], set after connect
peer.room_name       # Optional[str], set after connect
peer.role                    # Role.ROBOT | Role.OPERATOR | Role.OBSERVER
```

- The token needs `can_update_own_metadata=True`: every role sets its
  `lk.portal.role` and `lk.portal.version` attributes on connect.
- `connect` stores the peer's schema in the room, with the RPCs it declared,
  if it has either. That needs participant data blobs enabled on the server.
- `Observer.disconnect()` also stops a recording.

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
| `schema_name` | `portal/<hash of the yaml>`. |
| `get_schema()`, `get_raw_schema()` | The parsed schema, and the yaml text unchanged. |
| `call(method, **arguments)` | Calls one of its RPCs. See [RPC](#rpc). |
| `get_rpc_tools(prefix="")`, `get_rpc_tool_schemas(prefix="")` | See [RPCs as agent tools](#rpcs-as-agent-tools). |

| Error | When |
|---|---|
| `NoRobot` | No robot within `timeout` seconds. A robot on another protocol version is ignored and ends here. |
| `TimeSyncTimeout` | The robot is there, but its clock did not answer within `timeout` seconds. |
| `RobotRejected` | The robot's schema is not valid for this build, or differs from the `robot_schema=` given to the constructor. The message lists the differences. |

The `robot_schema=` check compares group names, field names, field order, dtypes
and telemetry fields. Rates, staleness, views, RPCs, `meta` and comments are
not compared.

A robot that comes back with a different schema is picked up again:
`on_robot_changed` fires and observations restart from its views.

## Send state and video

Robot only.

```text
robot.send_state(values, *, group=None, timestamp_us=None)
robot.send_video_frame(track_name, frame, width=None, height=None, timestamp_us=None)
```

- `values` is one flat dict and may span several groups. Each group whose
  fields are all present is sent, at most at its declared `rate`, so one call
  per control tick is enough. Calls in between are skipped silently.
- `group=` sends that group only.
- `frame` is a `uint8` `(H, W, 3)` RGB array, or raw RGB24 bytes with `width`
  and `height`. Both dimensions must be even. Frames beyond the camera's
  `rate` are skipped.
- `timestamp_us` defaults to `get_time_us()` at the call. Stamp the frame and the
  state of one reading from the same value.

| Error | When |
|---|---|
| `UnknownField`, `UnknownGroup` | A name the schema does not declare. |
| `MissingFields` | A group with only some of its fields. |
| `DtypeMismatch` | A `bool` sent to a numeric field, a number to a `bool` field, or a fraction, `nan` or `inf` to an integer field. `int` is accepted for floats. Received values come back as `bool`, `int` or `float`, in schema order. |
| `UnknownVideoTrack`, `WrongFrameSize`, `InvalidFrameDimensions` | The camera is not in the schema, the buffer is not `width * height * 3`, or a dimension is odd. |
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
| `on_observation_dropped(cb)` | | `ObservationDrop`: `view`, `timestamp_us`, `stream`. |
| `on_state(cb)` | `get_state(group)` | `State`: every sample of every group, as it arrives. |
| `on_video_frame(track_name, cb)` | `get_video_frame(track_name)` | `cb(track_name, VideoFrameData)`, as it arrives. |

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
  `set_raw_state(True)` is called, `on_state` is registered (it turns that on)
  or it is recording.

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
| `VideoFrameData` | `width`, `height`, `data` (RGB24), `timestamp_us`, `source` |
| `State` | `group`, `values`, `timestamp_us` |
| `Action` | `group`, `values`, `timestamp_us`, `sender`, `active`, `in_reply_to_ts_us` |
| `Telemetry` | `values`, `timestamp_us`, `sender` |
| `Keypoint` | `type`, `payload`, `timestamp_us`, `sender` |

- `source` is `Source.LIVE`, `Source.HELD` or `Source.OMITTED`, per the
  stream's `stall_behavior`. Outside an observation it is always `LIVE`.
- `values` holds the Python type of each field's dtype: `bool`, `int` or
  `float`.
- `frame_bytes_to_numpy_rgb(data, width, height)` turns a frame into an
  `(H, W, 3)` array.

## Actions

```text
op.send_action(values, *, group=None, timestamp_us=None, in_reply_to_ts_us=None)   # Operator
robot.on_action(cb)        # every action from the active operator
robot.get_action()         # {group: Action}, without groups past their max_age_ms
```

- `values` and `group` work as in `send_state`, with the same errors.
  `send_action` raises `NoRobot` before the robot is found.
- Pass the observation's exact `timestamp_us` as `in_reply_to_ts_us`. It fills
  `get_metrics().policy` and spaces the action by the observation it answers, so
  one answer per observation always goes out. Without it, actions are thinned
  to the group's `rate` by their own timestamp.
- The robot drops actions from anyone but the active operator, with no error
  on the sender's side.
- An action older than its group's `max_age_ms` on arrival is dropped. A key
  missing from `robot.get_action()` means stop.

State and actions are lossy. A command that must arrive goes over [RPC](#rpc).

### Action subscription

Operator and observer. `action_subscription` picks which actions reach
`on_action(cb)` and `get_action(group=None)`.

| Value | Delivers |
|---|---|
| `"none"` (default) | Nothing. |
| `"active"` | The active operator's actions: what the robot runs. |
| `"all"` | Every operator's actions, with `active` telling them apart. |

- `get_action(group)` returns the latest `Action` of that group or `None`.
  `get_actions()`, or `get_action()`, returns every group as a dict.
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
peer.get_operator_participants()             # List[Participant], this peer excluded
peer.get_observer_participants()
await peer.find_operator_participant(identity, timeout=10.0)   # waits for it and its schema
await peer.find_observer_participant(identity, timeout=10.0)
peer.on_operator_joined(cb) / peer.on_operator_left(cb)     # cb(identity)
peer.on_active_operator_changed(cb)                          # cb(identity | None)
```

- `set_active_operator` returns once the room has the change. The robot writes
  its own attribute. An operator or observer asks the robot over the reserved
  `portal.set_active_operator` RPC.
- The pointer starts unset, and a robot with no active operator drops every
  action. It stays on an operator that disconnects, so the same identity
  resumes on reconnect.
- It can be seeded in the robot's token with the attribute
  `lk.portal.active_operator`.

| Error | When |
|---|---|
| `NoRobot` | Operator or observer: no robot in the room within 1.5 s. A call made right after `connect` waits that long for the robot. |
| `NotConnected` | Robot: before `connect`. |
| `Rpc` | Code `2003`: the caller is neither an operator nor an observer. |

The handoff tutorial is [Control handoffs](../03-control-handoffs.md).

## Operators and observers

Every role reads the others. An operator or observer may describe itself with
a schema of its own, holding `meta`, and with the RPCs it declares.

```python
policy = Operator(schema="policy.yaml", robot_schema="robot.yaml")

@policy.rpc
async def run_task(prompt: str) -> str:
    """Run the policy on a task until it reports done."""

await policy.connect(url, token)

for peer in op.get_operator_participants():
    peer.identity                 # "policy-v1"
    peer.get_schema()             # ParticipantSchema, or None if it declared nothing
    peer.get_raw_schema()         # the yaml as stored, RPCs appended
    peer.get_rpc_tools()          # its RPCs as agent tools, see RPC

policy = await op.find_operator_participant("policy-v1")
await policy.call("run_task", prompt="pick up the cup")
```

- A participant that announced a schema is listed once the schema has arrived.
  One without a schema is listed at once.
- One with RPCs and no `schema=` gets a schema made from `version: 2`, its
  `role:` and the RPCs.
- `op.get_schema()` and `op.get_raw_schema()` on an operator or observer return
  its own schema.
- A schema with `state`, `action`, `telemetry`, `videos` or `views` is a
  robot's, and is refused as `schema=` on an operator or observer.

| Error | When |
|---|---|
| `Schema` | Construction: the schema is not valid, or is a robot's. |
| `NoParticipant` | `find_*_participant`: no such operator or observer within `timeout` seconds. |

## Time sync

Every peer syncs to the robot's clock in the background. It is always on.

```text
peer.get_time_us() -> int             # now on the robot's clock
peer.is_time_synced() -> bool
await peer.wait_time_synced(timeout=10.0)   # TimeSyncTimeout after timeout seconds
peer.on_time_synced(cb)          # first sync, and after each resync
```

- `find_robot_participant()` returns after the first sync. `connect()` does
  not wait for it. The first sync takes about 150 ms plus a round trip.
- Before the first sync `get_time_us()` is local time. From then on it never
  repeats, and goes backwards only when the robot's clock turns out more than
  1 s behind: a robot that restarted, or whose clock was set back. A smaller
  correction is absorbed gradually.
- `on_time_synced` never fires on the robot, or with
  `time_sync_source="system"`.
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
@peer.rpc                                     # or @peer.rpc(name=, description=, timeout=10.0)
peer.get_rpcs() -> List[Rpc]                  # what this peer declared
await participant.call(method, **arguments) -> Any
await peer.perform_rpc(method, payload="", destination=None, response_timeout_ms=None) -> str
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
except PortalError.Rpc as e:
    print(f"robot refused: {e}")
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
| `timeout` | `10.0` | Seconds a caller waits: `call()`, the agent tools, the code environment, and `perform_rpc` without `response_timeout_ms`. |

**Who may call.** Every peer and agent in the room may call every RPC. A
handler that serves only the active operator checks the caller itself, as
`follow` does above: `RpcError.NOT_AUTHORIZED` is `2003`.

**Parameters** come from the type hints: `bool`, `int`, `float`, `str`,
`list[T]`, `dict`, `Optional[T]`, `Literal[...]`, and a dataclass or
`TypedDict` for a nested object. A default makes a parameter optional.
`Annotated[T, "text"]` describes one. A parameter typed `RpcInvocationData`
gets the call itself (`caller_identity`, `payload`, `request_id`,
`response_timeout_ms`) and is not an argument. Anything else, a missing hint,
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
`handler raised <type>: <text>`. The caller gets `PortalError.Rpc`, with the
code and message in `str(e)`. Codes 1001 to 1999 belong to the LiveKit SDK.

**Raw calls.** `perform_rpc` sends a string and returns the reply text as
sent. An operator or observer calls the robot by default, the robot the active
operator, otherwise the one other Portal peer, else `NoPeer` or
`AmbiguousPeer`: pass `destination`. Without `response_timeout_ms` it waits
the timeout the destination declared for the method.

**Limits**, from the LiveKit SDK: `RpcError.message` 256 bytes and
`RpcError.data` 15 KB. Payloads between Portal peers have no 15 KB cap. To a
peer on the legacy RPC transport, a request over 15 KB fails with code `1402`
and a response with `1504`.

### RPCs as agent tools

Every RPC a peer declares is a tool an LLM can call.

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

```bash
livekit-portal code-env --url ... --token ...   # the same tools over MCP, on stdio
    --context notes/table-layout.md             # text or a file, into the system prompt
    --tool my_module:detect                     # a function the code can call
```

| Agent tool | Returns |
|---|---|
| `get_robot_schema()` | The robot's yaml, as written. |
| `run_code(code, wait_s=30)` | `{outputs, running}` once the code ends or after `wait_s`. One run at a time. |
| `get_outputs(wait_s=30)` | What a run that is still going has pushed since the last read. Each output goes to one reader. |
| `interrupt()` | Stops the run, and any task a run started that is still going. Variables are kept. |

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

A sink implements `livekit.portal.recording.Sink`:

```text
open(session: SessionInfo)       # session, identity, schema, raw_schema,
                                 # time_sync_source, started_at_us, get_time_us
write_state(state) / write_frame(track, frame) / write_action(action)
write_keypoint(keypoint) / write_metrics(metrics)
write_telemetry(telemetry)                    # optional
write_frame_dropped(track, timestamp_us)      # optional
close()
```

The archive layout and dataset conversion are in
[Recording](../04-recording.md).

## Metrics

```text
peer.get_metrics() -> PortalMetrics      # a snapshot
peer.reset_metrics()                 # zero the counters, keep the session
```

Counters are cumulative since construction or the last reset. Durations are
microseconds. Percentiles come from a rolling 256-sample window and are `None`
until the first sample.

Watch these four first:

| Metric | Healthy | A bad value means |
|---|---|---|
| `sync.observations_dropped` | flat | A stream set to `drop` is older than its `max_age_ms`. |
| `sync.observations_emitted` | rising at the view rates | Flat while state arrives: a view never completes. `on_observation_dropped` names the stream. |
| `rtt.rtt_us_p95` | stable | Spikes are the network. |
| `policy.e2e_us_p95` | under the control budget | This bounds the control loop. |

### `sync`

Operator and observer, summed over this peer's views.

| Field | Meaning |
|---|---|
| `observations_emitted` | Observations handed to callbacks. |
| `held_observations_emitted` | Those holding at least one sample past its `max_age_ms`. The stall detector under `stall_behavior: hold`. |
| `observations_dropped` | Ticks skipped because a stale stream was set to `drop`. |
| `frames_omitted` | Per camera: placeholder frames delivered under `omit`. |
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
| `frame_jitter_us`, `state_jitter_us`, `action_jitter_us` | RFC 3550 inter-arrival jitter, an EWMA with alpha 1/16. |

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

`reset_metrics()` zeroes only `resyncs` and `samples_rejected` here.

### `policy`

Filled on the side that receives correlated actions, normally the robot.

| Field | Meaning |
|---|---|
| `e2e_us_p50`, `e2e_us_p95` | From the observation's timestamp to the arrival of the action answering it: both network hops, the view's wait and inference. |
| `correlated_received` | Actions that carried `in_reply_to_ts_us`. |

All three stay empty unless the operator passes `in_reply_to_ts_us`.

### `observer`

`Observer` only, per recording. `reset_metrics()` does not clear it.

| Field | Meaning |
|---|---|
| `recording` | Whether a sink is being fed. |
| `frames_written` | Frames handed to the sink. |
| `frames_dropped` | Frames dropped because the sink fell behind. |
| `queued` | Records waiting for the writer thread. |

Logs name the cause of a drop, throttled. Counters give the totals. The log
tags are in [Troubleshooting](../06-troubleshooting.md).

## Errors

`PortalError` variants:

| Variant | Raised when |
|---|---|
| `AlreadyConnected` | `connect` on a connected peer. |
| `NotConnected` | A send, `perform_rpc`, `send_keypoint` or the robot's `set_active_operator` while not connected. |
| `Room` | Connecting or a transport call failed. Carries the server's message. |
| `NoRobot` | No robot in the room, or its schema has not arrived. |
| `RobotRejected` | `find_robot_participant`: the robot's schema cannot be used. |
| `Schema` | The schema is not valid. The message says what and where. |
| `SchemaFile` | Rust `Robot::from_file`: the file cannot be read. Python raises `OSError` from `open`. |
| `SchemaMismatch`, `SchemaFetch` | Why a robot was rejected. In Python they arrive inside `RobotRejected`. |
| `NoParticipant` | `find_operator_participant` or `find_observer_participant` timed out. |
| `RpcAfterConnect` | `@peer.rpc` or `register_rpc` after `connect`. |
| `InvalidRpc` | An RPC name that is not letters, digits, `_` and `-`, at most 64, or declared twice; a `timeout` not above 0. |
| `NoTelemetrySchema` | `send_telemetry` with no telemetry fields in the schema. |
| `UnknownGroup`, `UnknownField` | A group or field name the schema does not declare. |
| `MissingFields` | A sent group lacks some of its fields. |
| `DtypeMismatch` | A sent value's type disagrees with the declared dtype. |
| `UnknownView`, `InvalidView` | `remove_view` of a view this peer did not add, or `add_view` of one that does not fit the schema. |
| `UnknownVideoTrack`, `WrongFrameSize`, `InvalidFrameDimensions` | A bad `send_video_frame`. |
| `NoPeer`, `AmbiguousPeer` | `perform_rpc` without `destination` and no single peer to default to. |
| `Rpc` | The remote handler raised, or the call failed in transport. |
| `InvalidKeypoint` | A keypoint payload is not a JSON object. |
| `TimeSyncTimeout` | No clock sync with the robot in time. |
| `WrongRole` | Rust and FFI only. The Python classes do not have the methods a role cannot call. |

## Rust

```toml
[dependencies]
livekit-portal = { path = "path/to/portal/livekit-portal" }
```

```rust
use livekit_portal::{Operator, Options, Robot, Values};

let robot = Robot::from_file("portal.yaml", Options::default())?;
robot.connect(&url, &robot_token).await?;
let state: Values = [("j1".to_string(), 0.1f32.into())].into();
robot.send_state(&state, None, None)?;

let op = Operator::new(Options::default())?;
op.connect(&url, &operator_token).await?;
let found = op.find_robot_participant(std::time::Duration::from_secs(10)).await?;
let obs = op.get_observation(Some("policy"));
```

Method names match Python. The differences:

| Python | Rust |
|---|---|
| `Robot(schema)` | `Robot::new(yaml, options)`, `Robot::from_file(path, options)` |
| `Operator(schema=..., robot_schema=...)` | `Operator::with_schemas(Schemas { schema, robot_schema }, options)` |
| `@peer.rpc` | `peer.register_rpc(RpcMethod { name, description, params, timeout, handler })`. `params` is the JSON Schema; the handler gets the raw JSON payload. |
| `participant.call(method, **arguments)` | `participant.call(method, serde_json::json!({ .. }))`, returning a `serde_json::Value`. |
| `get_rpc_tool_schemas(prefix="")` | `get_rpc_tool_schemas(prefix)`, a `Vec<serde_json::Value>`. |
| Keyword arguments | `Options { e2ee_key, time_sync_source, action_subscription, .. }` |
| `add_view(name, rate, include, tick=...)` | `add_view(View { name, rate, include, tick })` |
| `bool`, `int`, `float` values | `TypedValue`, in a `Values` map (an `IndexMap`, in schema order). `TypedValue::F64` goes into any numeric field, whole for an integer one. |
| `record_to`, `get_rpc_tools`, the code environment | Python only |

| Crate | Holds |
|---|---|
| `livekit-portal-wire` | The wire format: schema parser, packed encoding, names. |
| `livekit-portal-core` | The protocol, with no I/O: sync, clock, roster. |
| `livekit-portal` | `Robot`, `Operator`, `Observer` over the LiveKit Rust SDK. |
| `livekit-portal-ffi` | UniFFI bindings behind the Python package. |
| `js/wasm` | The core compiled to WebAssembly, behind the browser package. |

## JS

The browser package in [`js/`](../../js) has the same methods in camelCase:
`new Robot(schemaYaml, options)`, `new Operator({ schema, robotSchema }, options)`,
`getActiveOperator()`, `getMetrics()`, `findRobotParticipant(timeoutMs)`. See
its [README](../../js/README.md) for setup and limits.

```ts
import { Operator, Robot, RpcError } from '@livekit/portal';

const robot = new Robot(schemaYaml);
await robot.registerRpc({
  name: 'move_to',
  description: 'Move the end effector to (x, y), in metres.',
  params: { type: 'object', properties: { x: { type: 'number' }, y: { type: 'number' } }, required: ['x', 'y'] },
  timeoutMs: 10_000,
  handler: async (call) => {
    if (call.callerIdentity !== robot.getActiveOperator()) throw new RpcError(2003, 'take control first');
    const { x, y } = JSON.parse(call.payload);
    return JSON.stringify(await moveTo(x, y));
  },
});

const found = await op.findRobotParticipant();
await found.call('move_to', { x: 0.2, y: 0.1 });       // the reply, parsed from JSON
found.getRpcToolSchemas('robot_');                      // [{ name, description, parameters }]
```

| Python | JS |
|---|---|
| `@peer.rpc` | `await peer.registerRpc({ name, description, params, timeoutMs, handler })`, before `connect`. `params` is the JSON Schema, written by hand. The handler gets `RpcInvocationData` with the raw JSON payload and returns the reply text: JSON, for `call()`. It rejects as `register_rpc` raises. |
| `participant.call(method, **arguments)` | `participant.call(method, args)`, resolving to the parsed reply. |
| `get_rpc_tool_schemas(prefix="")` | `getRpcToolSchemas(prefix = '')` |
| `get_schema()`, `get_raw_schema()` | The same, `getSchema()` and `getRawSchema()`: on the peer, a `Participant` and a `RobotParticipant`. A schema is its parsed JSON, keys as in the yaml. |
| `peer.identity`, `peer.room_name`, `peer.role` | `peer.identity`, `peer.roomName`, `peer.role` |
| `PortalError` | An `Error` with the core's message; an RPC failure is livekit-client's `RpcError`. |
| `record_to`, `send_video_frame` on a robot | Not in the browser. |
