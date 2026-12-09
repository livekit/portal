# Migrating to v0.4

v0.4 is a clean break from v0.3: the config classes, the yaml format and the
wire protocol all changed. Work through the steps in order.

## 1. Upgrade every peer together

v0.3 and v0.4 peers cannot share a room. A peer on another version is logged as
`[version-mismatch]` and left out of every roster, so an operator that raises
`PortalError.NoRobot` right after an upgrade is usually facing an old robot.

The browser package in `js/` speaks v0.4 too, with the limits in its
[README](../js/README.md).

## 2. Enable data blobs on the server

The robot stores its schema in the room as a participant data blob. LiveKit
Cloud has it on. On a self-hosted `livekit-server`:

```yaml
# livekit.yaml
enable_participant_data_blob: true
```

Without it, `robot.connect()` raises `PortalError.Room` with
`the schema was not stored`.

## 3. Rewrite the yaml

Only the robot loads it now. Everyone else fetches it from the room.

Before:

```yaml
version: 1
fps: 30
slack: 5
tolerance: 1.5
stall_behavior: freeze
action_max_age_ms: 200

videos:
  - { name: cam1, codec: h264 }
state:
  - { name: j1, dtype: f32 }
  - { name: gripper, dtype: bool }
action:
  - { name: j1, dtype: f32 }
  - { name: gripper, dtype: bool }
```

After:

```yaml
version: 2

state:
  - group: arm
    rate: 30
    fields:
      - { name: j1, dtype: f32 }
      - { name: gripper, dtype: bool }

action:
  - group: arm
    max_age_ms: 200
    fields:
      - { name: j1, dtype: f32 }
      - { name: gripper, dtype: bool }

videos:
  - { name: cam1, codec: h264, rate: 30, stall_behavior: hold }

views:
  - { name: policy, rate: 30, include: [arm, cam1] }
```

| v0.3 key | v0.4 |
|---|---|
| `version: 1` | `version: 2`. Version 1 and unknown keys are rejected. |
| `fps` | `rate` per group, camera and view. |
| `action_max_age_ms` | `max_age_ms` on each action group. |
| `stall_behavior: freeze`, `reuse_stale_frames` | `stall_behavior: hold` on that group or camera. |
| `tolerance`, `slack`, `max_lag_ms` | Gone. Raise `max_age_ms` on a group or camera to accept older samples. |
| `observation_sync: false` | `views: []`. |
| `state_reliable`, `action_reliable` | Gone. State and actions are lossy. Send what must arrive over [RPC](reference/api.md#rpc). |
| `raw`, `png`, `mjpeg` video | Gone. Video is WebRTC only: `h264`, `vp8`, `vp9`, `av1`, `h265`. |
| `rpcs:`, `agent_callable` | Gone: a `rpcs:` section is an error. RPCs are declared in code with `@robot.rpc`, and every one is offered to agents. To keep one from an agent, pass it a subset of `get_rpc_tools()`. |

- The shortest port keeps the flat lists and deletes the removed keys. The
  fields form one group named `default` at 30 Hz, with one view named `default`.
- Split state into groups when parts of the robot move at different rates.
  Field names stay unique across state groups.
- A view may name its `tick`: the entry of `include` that times its
  observations. The default is the first state group.
- `stall_behavior` is rejected on an action group.

See [Schema](reference/schema.md) and [Tuning](05-tuning.md).

## 4. Port the robot

```python
# Before
cfg = RobotConfig("session-1")
cfg.add_video("cam1")
cfg.add_state_typed([("j1", DType.F32), ("gripper", DType.BOOL)])
cfg.add_action_typed([("j1", DType.F32), ("gripper", DType.BOOL)])
cfg.set_fps(30)
cfg.set_e2ee_key(key)
robot = Robot(cfg)

# After
robot = Robot("portal.yaml", e2ee_key=key)
```

- `connect`, `send_state`, `send_video_frame` and `on_action` keep their shape.
- `send_state` takes every field of each group it covers. With several groups,
  pass them in one dict or name one with `group=`.
- State and video are thinned to their `rate`, so one call per control tick is
  enough.
- `robot.get_action()` returns `{group: Action}`. A group whose newest action is
  older than its `max_age_ms` is left out.
- `robot.set_active_operator(...)` is awaited, and returns once the room has
  the change.

## 5. Port the operator

```python
# Before
cfg = OperatorConfig("session-1")
cfg.add_video("cam1")
cfg.add_state_typed(...)
cfg.add_action_typed(...)
op = Operator(cfg)
op.on_observation(on_observation)
await op.connect(url, token)
await op.set_active_operator(op.identity)

# After
op = Operator()
op.on_observation(on_observation, view="policy")
await op.connect(url, token)
found = await op.find_robot_participant()     # fetches the robot's schema
await op.set_active_operator(op.identity)
```

- The operator declares nothing about the robot and takes any robot.
  `found.get_schema()` has the groups, fields, cameras, views and RPCs. One that
  needs a particular robot checks it, for example in `on_robot_changed`. The room
  comes from the token.
- `obs.state` and `obs.frames` are as before. `obs.groups[name]` adds each
  group's timestamp and `source`.
- `add_view` works only after the robot is found. Before that it raises
  `PortalError.NoRobot`.
- `Operator(meta={"description": "..."})` describes the operator to the other
  peers. It has no yaml.

## 6. Port the observer

```python
# Before
obs = Observer(ObserverConfig.from_yaml_file("portal.yaml", "session-1"))
await obs.connect(url, token)

# After
obs = Observer(action_subscription="active")
await obs.connect(url, token)
await obs.find_robot_participant()
obs.record_to(sink)
```

`action_subscription` now defaults to `"none"` on `Observer` too, so a recorder
passes `"active"` or `"all"`. `record_to` needs the robot's schema, so find the
robot first. See [Recording](04-recording.md).

## 7. Rename what is left

| v0.3 | v0.4 |
|---|---|
| `Portal`, `PortalConfig`, `RobotConfig`, `OperatorConfig`, `ObserverConfig` | `Robot`, `Operator`, `Observer`. |
| `add_state_typed`, `add_action_typed`, `add_video`, every `set_*` builder | The yaml, or a dict of the same shape. |
| `set_e2ee_key`, `set_time_sync_source`, `set_action_subscription` | Constructor arguments: `e2ee_key=`, `time_sync_source=`, `action_subscription=`. |
| `robot_identity()`, JS `robotIdentity` | `find_robot_participant()`, or `op.get_robot_participant().identity`. |
| `active_operator()`, `views()`, `metrics()` | `get_active_operator()`, `get_views()`, `get_metrics()`. Every method that returns a value starts with `get_`. |
| `now_us()`, `time_synced()` | `get_time_us()`, `is_time_synced()`. |
| `on_time_synced(cb)` | `is_time_synced()`. `find_robot_participant()` waits for clock sync. |
| `local_identity()` | `identity`, an attribute. |
| `operators()`, `observers()` | `get_participants()`: every operator and observer, each with `identity`, `role` and `get_schema()`. `find_participant(identity)` waits for one. |
| `on_operator_joined(cb)`, `on_operator_left(cb)` | `on_participants_changed(cb)`, called with the new list. |
| `DType`, `VideoCodec` enums | Lowercase strings in the schema: `f32`, `h264`. |
| `FrameSource.STALE` | `Source.HELD`. |
| `raw_values`, `raw_state` | Gone. Values are typed. |
| `TypedScalar`, JS `FieldValue` | `TypedValue`. |
| `screencast` on a video | Gone. |
| `on_drop(cb)`, `reset_metrics()` | `get_metrics()`: `sync.observations_dropped` counts the drops, from construction. |
| `sync.states_dropped`, `stale_observations_emitted`, `match_delta_us_*`, the `buffers` group | `sync.observations_dropped`, `held_observations_emitted`, `sample_age_us_*`. See [Metrics](reference/api.md#metrics). |
| `register_rpc_method(name, handler)`, `unregister_rpc_method` | `@peer.rpc` on a type-hinted function, before `connect`. In Rust, `register_rpc(RpcMethod { .. })`. See [RPC](reference/api.md#rpc). |
| A handler taking `RpcInvocationData` and returning a string | Keyword arguments checked against the type hints; the return value is sent as JSON. A parameter typed `RpcInvocationData` still gets the call. |
| `perform_rpc(name, json.dumps(args), destination=...)` | `participant.call(name, **args)`, which parses the reply. `perform_rpc` stays for raw text. |
| `RpcError.Error(code, message, data)` | `RpcError(code, message, data=None)`. |
| JS `registerRpcMethod`, `unregisterRpcMethod` | `await peer.registerRpc({ name, description, params, timeoutMs, handler })` before `connect`. |
| JS `peer.activeOperator`, `peer.metrics()` | `peer.getActiveOperator()`, `peer.getMetrics()`. |

## 8. Re-record before converting

`livekit-portal convert` now reads an archive as one view, with one row per
observation of it.

| v0.3 | v0.4 |
|---|---|
| One row per action | One row per observation of `--view` (default: the robot's first view). |
| `--max-stale-ms` defaults to 200 | Defaults to each stream's own `max_age_ms`. |
| `--fps` defaults to the measured state rate | Defaults to the view's rate. |
| Any archive converts | An archive recorded before v0.4 is refused: it does not hold the robot's schema. |

See [Recording](04-recording.md#how-rows-are-built).

## Wire format

A peer written against the v0.3 wire protocol must be rewritten. State and
actions moved from data packets to one data track per group, the payload has no
header, and the schema is the robot's yaml in the room. See
[Wire protocol](reference/wire-protocol.md).
