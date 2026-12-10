# Schema

The schema is the robot's yaml. It declares the robot's state and action
groups, videos, views and telemetry fields. RPCs are not in it: they are
[declared in code](#rpcs-declared-in-code), and Portal adds them to the schema
it stores.

- **Only the robot loads it.** On connect the robot stores the yaml in the
  room, and operators and observers fetch it with `find_robot_participant()`.
- **It describes the robot only.** Identity, credentials, the E2EE key and the
  clock source are constructor arguments. The schema as stored, with the
  RPCs Portal appends, is at most 50 000 bytes.
- **Its top level is a block mapping**: `key: value` lines from the first
  column, with no `...` end marker, so Portal can append the RPCs.

## Example

Only `version` is required.

```yaml
version: 2

meta:                               # free-form, on the schema
  description: "Two-arm mobile manipulator"

state:
  - group: arm
    rate: 100                       # samples per second, default 30
    max_age_ms: 20                  # default: two periods
    stall_behavior: drop            # drop | hold | omit
    meta: { description: "Left arm joints" }
    fields:
      - { name: j1, dtype: f32, meta: { unit: rad } }
      - { name: j2, dtype: f32, meta: { unit: rad } }
      - { name: gripper, dtype: bool }
  - group: base
    rate: 10
    stall_behavior: hold
    fields:
      - { name: vx, dtype: f32 }
      - { name: wz, dtype: f32 }

action:
  - group: arm
    rate: 30
    max_age_ms: 200                 # the deadman of this group
    fields:
      - { name: j1, dtype: f32 }
      - { name: j2, dtype: f32 }
      - { name: gripper, dtype: bool }

telemetry:
  - { name: power/battery_v, dtype: f32 }
  - { name: motors/left/temp_c, dtype: f32 }

videos:
  - name: front
    codec: h264                     # h264 | vp8 | vp9 | av1 | h265
    rate: 30
    max_age_ms: 100
    stall_behavior: omit
    max_bitrate_kbps: 8000
    width: 1280
    height: 720
    simulcast: false
    meta: { description: "Scene camera, 90 degree lens" }
  - { name: wrist, codec: vp8, rate: 15 }

views:
  - { name: balance, rate: 100, include: [arm] }
  - { name: policy, rate: 10, include: [arm, base, front, wrist], tick: front }
```

Fields listed straight under `state:` or `action:`, as bare
`{ name, dtype }` entries, form one group named `default` at 30 Hz. A list is
either all groups or all bare fields.

## Top level

| Key | Type | Default | Description |
|---|---|---|---|
| `version` | int | **required** | Version of the schema format. Currently `2`. Any other value is rejected. |
| `meta` | map | `{}` | Free-form, here and on a group, field or video. Portal carries it and never reads it. Use it for descriptions, units, limits and frames of reference. |
| `state` | list | `[]` | State groups, sent by the robot. |
| `action` | list | `[]` | Action groups, sent by operators. |
| `telemetry` | list | `[]` | Telemetry fields. |
| `videos` | list | `[]` | Video streams, from cameras for instance, sent by the robot. |
| `views` | list | one view of everything | Observations offered to every operator and observer. |

An unknown key at any level is an error, and so is `rpcs`: Portal writes it.

## `state` and `action`

A group is a named set of fields sent together at one rate, on its own LiveKit
data track.

| Key | Type | Default | Description |
|---|---|---|---|
| `group` | string | **required** | Letters, digits, `_` and `-`, in segments separated by dots: `arm`, `arm.left`. |
| `rate` | number | `30` | Samples per second, from 0.01 to 10000. The sender thins the group to it: the robot for state, the operator for actions. It also sets the default `max_age_ms`. |
| `max_age_ms` | int | two periods | How old a sample may be in an observation. On an action group, how long an action stays valid on the robot. |
| `stall_behavior` | string | `drop` | What a view does with a sample past `max_age_ms`: `drop`, `hold` or `omit`. State groups only: an action group that sets it is rejected. |
| `fields` | list | **required** | At least one field. |
| `meta` | map | `{}` | Free-form. |

A field:

| Key | Type | Description |
|---|---|---|
| `name` | string | **required**, not blank. Unique across the state groups, and across the action groups. A state field and an action field may share a name. |
| `dtype` | string | **required**. Lowercase, from the table below. |
| `meta` | map | Free-form. |

| dtype | Bytes | Use it for |
|---|---|---|
| `f64` | 8 | Full precision. |
| `f32` | 4 | Joint angles. |
| `i32`, `i16`, `i8` | 4, 2, 1 | Signed indices, modes, counters. |
| `u32`, `u16`, `u8` | 4, 2, 1 | Unsigned indices and counters. |
| `bool` | 1 | Gripper open, estop. |

- **Field order is the wire layout.** Values are packed in the order listed.
- A group above 1200 bytes per sample is split across packets. The robot logs
  a warning at construction.

How to pick `rate`, `max_age_ms` and `stall_behavior` is in
[Tuning](../05-tuning.md).

## `telemetry`

A flat list of `{ name, dtype, meta }` fields that any peer may send.
Telemetry has no rate, is never thinned and never enters an observation.

## `videos`

| Key | Type | Default | Description |
|---|---|---|---|
| `name` | string | **required** | The video's name and its track name. Letters, digits, `_` and `-`, in segments separated by dots, not starting with `portal.`. Unique, and different from every state group name. |
| `codec` | string | **required** | `h264`, `vp8`, `vp9`, `av1` or `h265`. Lowercase. AV1 and H265 depend on both peers negotiating them. |
| `rate` | number | `30` | Frames per second. The sender thins to it. |
| `max_age_ms` | int | two periods | How old a frame may be in an observation. |
| `stall_behavior` | string | `drop` | `drop`, `hold` or `omit`. |
| `max_bitrate_kbps` | int | 10 000 | A ceiling, not a target. |
| `width`, `height` | int | none | The size of the frames you will send. Set both or neither. Without them the encoder is set up for 640x480, and larger frames go out with added latency. With them, `omit` can deliver a placeholder before the first frame. Frames must have even dimensions. |
| `simulcast` | bool | `false` | Publish several spatial layers. Pays off only with several operators on links of differing quality. |
| `meta` | map | `{}` | Free-form. |

Portal receives video with zero playout delay. The setting is process-wide and
must be in place before the first LiveKit connection: if something else in the
process connected first, Portal logs `[playout-delay]` at `debug` and receives
with the default delay.

## `views`

A view is an observation a consumer can ask for.

| Key | Type | Description |
|---|---|---|
| `name` | string | **required**. Unique. |
| `rate` | number | **required**. Observations per second. |
| `include` | list | **required**. Names of state groups and videos. Not empty, no duplicates. |
| `tick` | string | The entry of `include` whose samples time the observations. Default: the first state group, or the first video in a view of videos. |

- **One stream sets the tick.** A view produces an observation on that
  stream's samples, thinned to the view's rate. If it stops, the view stops,
  so pick the stream the consumer cannot work without.
- **No `views:` key.** One view named `default` holds every state group and
  video, at the rate of the first state group (the first video if there is
  no state).
- **`views: []`.** No observations. Peers read `on_state`, after
  `set_raw_state(True)`, and `on_video_frame`.
- An operator or observer can add views of its own with `add_view`.

The rule a view follows is in [Synchronization](synchronization.md).

## RPCs declared in code

A peer declares its RPCs in code before `connect`: `@robot.rpc` in Python,
`register_rpc` in Rust, `registerRpc` in JS. See [RPC](api.md#rpc). At `connect`, Portal stores the
schema with one line per RPC appended, so `get_raw_schema()`, other peers and
agents see one schema:

```yaml
# Added by Portal from the robot's code.
rpcs:
  - {"name":"move_to","description":"Move the end effector to (x, y), in metres.","params":{"type":"object","properties":{"x":{"type":"number"},"y":{"type":"number"}},"required":["x","y"]},"timeout":10}
```

| Key | Description |
|---|---|
| `name` | Letters, digits, `_` and `-`, at most 64, so every name is a valid tool name. Unique. |
| `description` | What the RPC does, for an agent. |
| `params` | JSON Schema of the payload, a JSON object of the arguments. |
| `timeout` | Seconds a caller waits, above 0 and at most 3600. Default 10. |

A hidden RPC (`hidden=True`) is left out, so it does not change the schema's
name. The schema's name is the hash of this final text. A `rpcs:` section in a
schema you write is an error.

## An operator's or observer's schema

An operator or observer has no yaml. It passes `meta`, a free-form map, to its
constructor: `Operator(meta={"description": "..."})`. At connect Portal stores,
as its schema, always, even when `meta` is empty:

```yaml
# Written by Portal
version: 2
meta: {"description":"Pi0 policy, fine-tuned on tabletop pick and place."}
rpcs:
  - {"name":"run_task","description":"Run the policy on a task until it reports done.","params":{"type":"object","properties":{"prompt":{"type":"string"}},"required":["prompt"]},"timeout":10}
```

`rpcs:` is there only when it declared RPCs. `meta` and each RPC are compact
JSON on one line. Other peers read it with `participant.get_schema()` (`.meta`,
`.rpcs`) and `get_raw_schema()`, from
[`get_participants()`](api.md#operators-and-observers).

## Schema ID

The schema's name is `portal/` followed by the first 8 bytes, in hex, of the
SHA-256 of the stored yaml text, RPCs included. Every data track is tagged with it, and the robot
announces it. Any change to the file, a comment included, gives a new ID.

## Errors

A schema that is not valid raises `PortalError.Schema` at construction, with
the entry at fault. A yaml parse error also quotes the lines around it:

```
unsupported schema version 1; this build supports version 2
yaml parse error: error: line 2 column 1: unknown field `tolerance`, expected one of version, meta, state, action, telemetry, videos, views, rpcs
yaml parse error: error: line 3 column 24: unknown variant `float64`, expected one of f64, f32, i32, i16, i8, u32, u16, u8, bool
yaml parse error: error: line 3 column 27: unknown variant `theora`, expected one of h264, vp8, vp9, av1, h265
invalid schema: `rpcs` is not a schema section: declare RPCs in code, with the `rpc` decorator in Python or `register_rpc` in Rust
invalid schema: state: mixes groups with bare fields; use one form
invalid schema: the top level must be a block mapping, `key: value` lines from the first column, with no `...` end marker: Portal appends the RPCs declared in code to it
```
