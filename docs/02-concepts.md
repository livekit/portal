# Concepts

A policy on another machine controls a robot arm. It needs camera frames and
joint positions to choose an action. A human may need to take over, and a
recorder may need to save the whole session. Portal connects these processes
in one LiveKit room. This page explains the ideas the rest of the docs build
on:

1. Robots, operators and observers have distinct [roles](#roles).
2. The robot describes itself in a [schema](#the-schema) that every other
   participant fetches.
3. State is published in [groups](#groups-and-views), and read through views.
4. The [control loop](#the-control-loop) turns observations into actions.
5. One operator [controls](#control) the robot at a time.
6. Commands that need an answer use [RPC](#rpc).

## Roles

The class you construct sets the role.

| Class | Use it to | Sends | Receives |
|---|---|---|---|
| `Robot` | Connect cameras and hardware | Frames and state | Actions from the active operator |
| `Operator` | Run a policy or a teleoperation UI | Actions | Observations, state and frames |
| `Observer` | Record or supervise | Nothing that moves the robot | Observations, state, frames and the actions it subscribes to |

A session has one robot and any number of operators and observers. A policy
and a human are both operators. A recorder is an observer: it can transfer
control but cannot send actions. Any role can send keypoints and telemetry.

## The schema

The robot describes itself in one yaml, the **schema**: its state and action
groups, cameras, views and telemetry fields. Only the robot loads the file. It
stores the yaml in the room, with the [RPCs](#rpc) it declares in code, and
operators and observers fetch it when they find the robot.

```python
robot = Robot("portal.yaml")
await robot.connect(url, token)               # stores the schema in the room

op = Operator()
await op.connect(url, token)
found = await op.find_robot_participant()     # fetches it, syncs to the robot's clock

found.get_schema()        # parsed: groups, fields, views, rpcs, meta
found.get_raw_schema()    # the yaml as written, comments included, RPCs appended
```

`meta:` is free-form and can sit on the schema, a group, a field or a camera.
Portal carries it and never reads it, so it is the place for units,
limits and descriptions. `get_raw_schema()` is a description of the robot you
can hand to a model as context.

An operator takes any robot. One that needs a particular robot checks
`found.get_schema()` itself, for example in `on_robot_changed`.

Operators and observers have no yaml. One describes itself with a free-form
`meta`, as in `Operator(meta={"description": "Pi0 policy"})`, and every peer
reads the others from `get_participants()`, each with its `role` and
`get_schema()`.

See [Schema](reference/schema.md) for every key.

## Groups and views

Different loops read the robot at different rates. A balance controller wants
joint state at 100 Hz. A policy wants joints and a camera at 10 Hz.

- A **group** is a named set of state or action fields sent together, at the
  group's `rate`.
- A **view** is an observation a consumer asks for: which state groups and
  cameras, and how often.

```yaml
state:
  - group: arm
    rate: 100
    fields: [{ name: j1, dtype: f32 }, { name: j2, dtype: f32 }]
  - group: base
    rate: 10
    fields: [{ name: vx, dtype: f32 }, { name: wz, dtype: f32 }]

videos:
  - { name: front, codec: h264, rate: 30 }

views:
  - { name: balance, rate: 100, include: [arm] }
  - { name: policy, rate: 10, include: [arm, base, front] }
```

Views in the schema are available to every operator and observer. A
participant can also add its own with `add_view`, after it has found the robot.

Two more keys shape a view:

- **`tick`** names the group or camera in `include` whose samples time the
  observations. It defaults to the first state group.
- **`max_age_ms` and `stall_behavior`**, set on a group or camera, say what a
  view does when that stream goes quiet: `drop` the observation (the default),
  `hold` the old sample, or `omit` it and deliver a placeholder. A sample's
  `source` tells you which happened.

See [Tuning](05-tuning.md) for how to choose these values.

## The control loop

```mermaid
sequenceDiagram
    participant R as Robot
    participant L as LiveKit room
    participant O as Operator
    participant M as Policy

    loop each group and camera at its rate
        R->>L: send_state / send_video_frame, stamped T
    end
    L-->>O: samples, each with its own delay
    Note over O: view: newest sample of each<br/>stream at or before T
    O-->>M: on_observation(obs)
    M-->>O: action
    O->>L: send_action(action, in_reply_to_ts_us=T)
    L-->>R: on_action(action), if the sender holds control
```

Every sample carries a timestamp on the robot's clock, and every participant
syncs to that clock. That is what lets a view line streams up by when they were
captured, not by when they arrived.

**An observation at time T holds, from each group and camera in its view, the
newest sample stamped at or before T.** T is the timestamp of the tick stream's
sample. Samples are never consumed, so any number of views read the same
streams at their own rates.

```python
def on_observation(obs):
    obs.view                    # "policy"
    obs.timestamp_us            # T
    obs.state                   # every field of every group, in one dict
    obs.groups["base"].source   # Source.LIVE, HELD or OMITTED
    obs.frames["front"]         # VideoFrameData: packed RGB24 in .data

    op.send_action(policy(obs), in_reply_to_ts_us=obs.timestamp_us)

op.on_observation(on_observation, view="policy")
```

Values come back in their declared types: a `bool` field is a `bool`, an `i8`
field is an `int`. Convert a frame with `frame_bytes_to_numpy_rgb(frame.data,
frame.width, frame.height)`, which returns a `(H, W, 3)` RGB view over the
bytes. Frames you send use the same layout, with even width and height.

`in_reply_to_ts_us` names the observation an action answers. The robot uses it
to measure the full capture-to-action latency, and recordings use it to pair
the action with what the operator saw.

On the robot, an action group's `max_age_ms` is a deadman: an action older
than that is not run.

Callbacks fire on the asyncio loop that called `connect()`. Keep them short: a
slow callback costs you frames. An exception in a callback is logged and the
session keeps running.

See [Synchronization](reference/synchronization.md) for the full rule and
[API](reference/api.md) for every callback.

## Control

The robot runs actions from exactly one operator at a time, the **active
operator**. It is one piece of state the robot publishes to the room.

```mermaid
flowchart TD
    P["operator<br/><b>policy-v1</b>"]
    H["operator<br/><b>human</b>"]
    G{"sender is the<br/>active operator?"}
    P -- actions --> G
    H -- actions --> G
    G -- "yes" --> OK["on_action fires"]
    G -- "no" --> DROP["dropped"]
    subgraph R["robot, active_operator = policy-v1"]
        G
        OK
        DROP
    end
    style DROP stroke-dasharray: 4 4
```

Any participant can read it. An operator or observer changes it with one call,
and nobody reconnects:

```python
await human.set_active_operator(human.identity)   # take over
await human.set_active_operator("policy-v1")               # hand back
```

Three behaviors to know:

- **Control starts unset.** A fresh robot drops every action until an operator
  claims control.
- **Inactive operators get no error.** Their `send_action` calls succeed and
  the robot drops the samples. Read `get_active_operator()` to know whether you are
  the one being run.
- **Control survives a disconnect.** The robot keeps pointing at the same
  identity, so a reconnect resumes control. To move it, someone sets a new
  identity.

See [Control handoffs](03-control-handoffs.md) for a human takeover and a
supervisor, end to end.

## RPC

Observations and actions flow continuously and may be lost. A command that
happens once and needs an answer, such as homing or calibration, goes over RPC.
A peer declares its RPCs in code, as functions, and any participant calls them
with keyword arguments:

```python
@robot.rpc                                                    # on the robot, before connect
async def move_to(x: float, y: float, speed: Annotated[float, "m/s"] = 0.1) -> str:
    """Move the end effector to (x, y), in metres."""
    return "done"

reply = await found.call("move_to", x=0.2, y=0.1)             # on the operator: "done"
```

The name is the function's, the description its docstring, and the parameters
its type hints. Portal adds every RPC to the schema it stores, so everyone who
fetches the schema knows what it can call, and checks each call's arguments
against the hints. Every RPC is also a tool an LLM agent can call:

```python
found = await op.find_robot_participant()
tools = found.get_rpc_tools()            # LiveKit Agents function tools
specs = found.get_rpc_tool_schemas()     # {name, description, parameters} dicts
```

RPC does not pass through the active-operator gate: a handler that must
refuse other callers checks `call.caller_identity` itself, see
[RPC](reference/api.md#rpc). To keep an
RPC from an agent, pass the agent a subset of the tools. Operators and
observers declare RPCs the same way, such as a policy's `run_task`.

See [RPC in the API reference](reference/api.md#rpc) for types, errors and
timeouts.

## Recording

An observer can record alongside the loop without taking part in it. It writes
every state sample, frame, action and keypoint as it arrives, each with its own
timestamp on the robot's clock, so alignment is a choice you make after the
fact.

See [Recording](04-recording.md) to record a session and build a dataset.

## Next steps

- [Control handoffs](03-control-handoffs.md) and [Recording](04-recording.md).
  The two tutorials that build on this page.
- [Tuning](05-tuning.md). Rates, staleness and views for your robot.
- [API](reference/api.md) and [Schema](reference/schema.md). The full surface.
