# Wire protocol

What a peer written with another LiveKit SDK needs to interoperate: the
robot's schema, the track names and the packing rule below.

The Rust crate `livekit-portal-wire` is the reference implementation, with no
LiveKit dependency. Golden vectors to check another implementation against are
in [`livekit-portal-wire/vectors/`](../../livekit-portal-wire/vectors).

## Transport map

| Channel | Name | LiveKit primitive | Publisher |
|---|---|---|---|
| Schema | `portal/<hash>` | participant data blob | every peer |
| State | `portal.state.<group>` | data track, one per group | robot |
| Action | `portal.action.<group>` | data track, one per group | each operator |
| Telemetry | `portal.telemetry` | data track | any role |
| Video | the camera name | WebRTC video track | robot |
| Clock | `portal_clock` | data packet, lossy | robot answers, others ping |
| Keypoint | `portal_keypoint` | data packet, reliable | any role |
| Active operator | `portal.set_active_operator` | RPC | robot answers |

Names are exact and case-sensitive. A peer ignores every track and topic it
does not know, so other applications can share the room.

State, action and telemetry are lossy. Send a command that must arrive over
[RPC](#rpc).

## Identity, roles, and discovery

The room name and participant identities come from the access token. On
connect, every Portal peer sets participant attributes on itself, which needs
the `canUpdateOwnMetadata` grant.

| Attribute key | Value | Set by |
|---|---|---|
| `lk.portal.role` | `"robot"`, `"operator"` or `"observer"` | every peer |
| `lk.portal.version` | protocol version, currently `"4"` | every peer |
| `lk.portal.schema` | the schema's name, `portal/<hash>` | every peer |
| `lk.portal.active_operator` | active operator identity, or `""` | robot |

- The robot is the remote participant with `lk.portal.role == "robot"`.
- A participant with no `lk.portal.role` is not a Portal peer and is ignored.
- Peers only recognise each other when `lk.portal.version` matches exactly. A
  peer with a missing or different version is left out of every roster.

## Schema

The schema is the robot's yaml, described in [Schema](schema.md).

- **Name.** `portal/` followed by the first 8 bytes of the SHA-256 of the yaml
  text, in lowercase hex.
- **Storage.** The robot stores the yaml text as a LiveKit participant data
  blob under the schema ID (name above, encoding `portal-yaml/2`), then
  announces the name in `lk.portal.schema`. The server must have data blobs
  enabled: on in LiveKit Cloud, `enable_participant_data_blob: true` on a
  self-hosted `livekit-server`.
- **Fetch.** A peer reads `lk.portal.schema` from the robot, fetches the blob
  with that schema ID from the robot participant, and checks that the text
  hashes to the name.
- **Tag.** Every state, action and telemetry data track is published with that
  schema ID and the frame encoding `portal-packed/1`. A robot subscribes to an
  operator's action tracks only when their schema ID names its own schema.

There is no schema data in a payload. A payload is readable only with the
yaml.

An operator or observer stores and announces its own schema the same way, at
every connect, even when it is empty:

```yaml
# Written by Portal
version: 2
meta: {"description":"..."}
rpcs:
  - {"name":"run_task","description":"...","params":{...},"timeout":10}
```

`meta` and each RPC are compact JSON on one line, and `rpcs:` is there only
when it declared RPCs. Other peers list it once this schema has arrived.

## State, action and telemetry

One data track per group. One data track frame per sample.

**Timestamp.** The sample's timestamp is the frame's `user_timestamp`: `u64`
microseconds since the Unix epoch, on the robot's clock.

**State and telemetry payload.** The group's field values, packed in yaml order
at each field's width, little-endian. No header, no padding.

```
[field 0][field 1]...[field n-1]
```

**Action payload.** The same, prefixed with the timestamp of the observation
the action answers. `0` means none.

```
[u64 in_reply_to][field 0][field 1]...[field n-1]
```

A payload whose length does not match the group, or with a `bool` byte other
than `0` or `1`, is dropped.

Example, for a state group `arm.left` with fields `j1: f32`, `j2: f32` and an
action group with `j1_cmd: f32`, `j2_cmd: f32`:

| Sample | Track | Payload, hex |
|---|---|---|
| state `j1 = 0.5`, `j2 = -1.25` | `portal.state.arm.left` | `0000003f 0000a0bf` |
| action `0.25`, `0.75`, no reply | `portal.action.arm.left` | `0000000000000000 0000803e 0000403f` |
| the same, replying to `1700000000123456` | `portal.action.arm.left` | `40222018240a0600 0000803e 0000403f` |

Rates:

- A robot publishes a state group no faster than its declared `rate`. Portal
  sends a sample only if its timestamp is at least 0.8 periods after the last
  one sent. Receivers rely on that gap, so a robot of your own must keep it
  too. The same holds for video frames.
- An operator publishes an action group no faster than its declared `rate`,
  by the same test. An action that answers an observation is tested on the
  observation's timestamp (`in_reply_to`) instead of its own.
- Telemetry is never thinned.

### dtype reference

| dtype | Width | Encoding, little-endian |
|---|---|---|
| `f64` | 8 | IEEE-754 double |
| `f32` | 4 | IEEE-754 float |
| `i32` | 4 | signed two's complement |
| `i16` | 2 | signed two's complement |
| `i8` | 1 | signed two's complement |
| `u32` | 4 | unsigned |
| `u16` | 2 | unsigned |
| `u8` | 1 | unsigned |
| `bool` | 1 | `0` false, `1` true |

On encode, an out-of-range integer saturates to the dtype's min or max, and
`NaN` becomes `0` for an integer and `false` for `bool`; `f32` and `f64` keep
`NaN`. Nothing on the wire says that a value saturated. On decode, a `bool`
byte other than `0` or `1` makes the payload invalid, and it is dropped.

## Video

One WebRTC video track per camera, named after the camera in the schema, with
the codec the schema declares: `h264`, `vp8`, `vp9`, `av1` or `h265`. There is
no other video transport.

**Every frame must carry `user_timestamp`** in its LiveKit frame metadata, in
microseconds on the robot's clock. The publisher enables
`FrameMetadataFeatures.user_timestamp` on the track. A frame without it cannot
be placed in an observation and is skipped.

Portal publishes with `max_framerate` set to twice the camera's `rate`, and
with simulcast off unless the schema says otherwise. Neither is required for
interop.

## Clock

Time sync, NTP-style. Every peer except the robot estimates the robot's clock
from a ping and pong exchange on the data packet topic `portal_clock`. Packets
are lossy, so retransmits cannot inflate the round trip, and addressed to one
participant, never broadcast. All integers are little-endian.

```
ping  [u8 kind = 0][u32 seq][u64 t1]                    peer to robot, 13 bytes
pong  [u8 kind = 1][u32 seq][u64 t1][u64 t2][u64 t3]    robot to pinger, 29 bytes
```

`t1` is when the peer sent the ping, on its own clock. The robot answers every
ping, echoing `seq` and `t1` and adding `t2` (ping received) and `t3` (pong
sent), both on the robot's clock. The peer notes `t4` when the pong arrives and
computes:

```
offset = ((t2 - t1) + (t3 - t4)) / 2      robot clock minus local clock
rtt    = (t4 - t1) - (t3 - t2)
```

Portal pings at 20 Hz until synced, then at 1 Hz, and uses the offset of the
sample with the smallest `rtt` in the last 10 s.

A packet with an unknown kind or the wrong length is ignored. A robot of your
own must answer pings, or Portal peers never sync. A peer whose host clock
already matches the robot's (PTP, NTP) can skip the exchange and stamp with its
own clock.

## Active operator

The robot accepts actions from exactly one operator at a time, named by its
`lk.portal.active_operator` attribute. An empty string means none, and the
robot drops every action.

The robot writes the attribute itself. Any other peer asks it to, with one
reserved RPC:

| RPC method | Registered on | Payload | Reply |
|---|---|---|---|
| `portal.set_active_operator` | robot | new identity, or `""` to clear | `""` on success |

The payload is the raw identity string, not JSON. Error codes: `2001` the robot
is not connected, `2002` the attribute write failed, `2003` the caller is
neither an operator nor an observer. A caller's role attribute can reach the
robot after its RPC does, so the robot waits up to 1.5 s for an unknown caller
to appear before refusing.

When the active operator disconnects, the robot keeps the attribute, so a
reconnect with the same identity resumes control.

## Keypoint

A free-form annotation, broadcast as a **reliable** data packet on
`portal_keypoint`. The payload is UTF-8 JSON:

```json
{"type": "recording", "payload": {"task_description": "pick the blue cube"}, "timestamp_us": 1790184569394000}
```

- `type` is any string and `payload` any JSON object. `payload` may be omitted
  and reads as `{}`. Portal interprets neither.
- `timestamp_us` is where the mark belongs, on the robot's clock.
- Receivers drop malformed packets and packets from participants that are not
  a recognised Portal peer.

## RPC

Beyond the one reserved method, RPC is plain LiveKit RPC. Method names starting
with `portal.` are reserved.

A peer's stored schema ends with an `rpcs:` list that Portal writes from the
RPCs declared in code, one compact JSON object per line: `name`, `description`,
`params` (the JSON Schema of the payload) and `timeout` in seconds, above 0
and at most 3600. See
[Schema](schema.md#rpcs-declared-in-code). The payload of a declared RPC is a
JSON object of its arguments, and the reply is JSON. A caller that gives no
timeout waits the declared `timeout`.

See [RPC](api.md#rpc) for the SDK-level surface.

## End-to-end encryption

If the Portal peers use E2EE, set the same shared key on your client through
your SDK's E2EE support before connecting.

LiveKit encrypts media tracks, data tracks and data packets below the layouts
above, so the formats are unchanged. Both ends must use the same key or all
traffic fails to decrypt, silently. See [E2EE](e2ee.md).

## Minimal implementation checklist

To act as an **operator** against a Portal robot:

1. Connect with a token granting `canUpdateOwnMetadata`. Set `lk.portal.role`
   to `"operator"` and `lk.portal.version` to `"4"`.
2. Find the robot: the remote participant with `lk.portal.role == "robot"`.
   Read `lk.portal.schema`, fetch that blob from it and parse the yaml.
3. Ping the robot on `portal_clock` and estimate its clock.
4. Subscribe to its video tracks by camera name and read `user_timestamp` from
   each frame's metadata.
5. Subscribe to the `portal.state.<group>` data tracks you need. Unpack each
   frame with the group's fields. The frame's `user_timestamp` is the sample's
   timestamp.
6. Build observations by timestamp, or consume the streams independently. See
   [Synchronization](synchronization.md).
7. Claim control: call `portal.set_active_operator` on the robot with your
   identity.
8. Publish one `portal.action.<group>` data track per action group, tagged with
   the robot's schema ID, and send packed actions.

To act as a **robot** against Portal operators:

1. Connect with the same grant. Set `lk.portal.role` to `"robot"` and
   `lk.portal.version` to `"4"`.
2. Store the yaml as a data blob under its schema ID and set `lk.portal.schema`
   to the name.
3. Answer every ping on `portal_clock`.
4. Publish one video track per camera. Enable
   `FrameMetadataFeatures.user_timestamp` and stamp every frame.
5. Publish one `portal.state.<group>` data track per state group, tagged with
   the schema ID, with timestamps from the same clock as your frames.
6. Register the `portal.set_active_operator` RPC. On call, write the payload to
   your `lk.portal.active_operator` attribute.
7. Subscribe to the `portal.action.<group>` tracks of operators. **Drop any
   action whose sender is not your active operator,** and any older than the
   group's `max_age_ms`.

## Reference

- [Schema](schema.md). The yaml every payload is read with.
- [Synchronization](synchronization.md). How separate streams become
  observations.
- [RPC](api.md#rpc). The SDK-level RPC surface.
- [E2EE](e2ee.md). Shared-key encryption setup.
