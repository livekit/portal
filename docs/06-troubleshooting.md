# Troubleshooting

If data is missing or the robot does not respond, start with the
[symptoms](#symptoms). If you have a warning such as `[schema-mismatch]`, look
it up under [warning tags](#warning-tags).

## Logs

Set `RUST_LOG` before importing the library. The default level is `info`.

```bash
RUST_LOG=warn python robot.py                # warnings and errors only
RUST_LOG=livekit_portal=debug python ...     # everything from Portal
RUST_LOG=off python robot.py                 # silence it
```

A healthy session at `info` goes quiet after the connect and track lines. A
steady run of `warn` lines means a stream is under pressure. Warnings are
throttled, so for totals read `peer.get_metrics()`
([Metrics](reference/api.md#metrics)).

## Symptoms

### Nothing is arriving

The operator connects and `on_observation` never fires.

1. **Did this peer find the robot?** The room comes from the token, and two
   peers in different rooms never meet.

   ```python
   found = await op.find_robot_participant()   # raises NoRobot
   ```

   `NoRobot` with a [`version-mismatch`](#version-mismatch) line means the robot
   runs another Portal release. With a [`schema`](#schema) line, its schema
   could not be used.
2. **Does the view exist?** `[v.name for v in op.get_views()]` lists them. A schema
   with `views: []` has none. With several, pass the name:
   `op.on_observation(cb, view="policy")`.
3. **Is every stream in the view arriving?** With the default
   `stall_behavior: drop`, one silent group or camera drops every observation,
   and `get_metrics().sync.observations_dropped` climbs. Per-stream
   `transport.states_received` and `frames_received` show which one is silent.

4. **Is the view's tick stream arriving?** A view produces nothing, and reports
   no drop, while the stream that times it is silent. See
   [Views](05-tuning.md#views).
5. **Is state arriving at all?** After `op.set_raw_state(True)`,
   `op.on_state(lambda s: print(s.group))` fires on every sample, whatever the
   views are. If it fires, the problem is the
   view. If not, it is transport or the room.

### Observations are dropped

`sync.observations_dropped` climbs. A stream in the view had no sample within
its `max_age_ms`.

- The robot's loop misses the declared `rate`. Compare `transport.states_sent`
  per second on the robot against it.
- A camera stalled. Its `transport.frames_received` stops climbing.
- `max_age_ms` is below two periods of the stream.

Fix the sender, raise `max_age_ms`, or set `stall_behavior` to `hold` or
`omit`. See [Tuning](05-tuning.md#stall_behavior).

### A frame or field is missing from an observation

A `KeyError` on `obs.frames["cam1"]` or `obs.groups["arm"]` means the view's
`include` does not list it. `op.get_robot_participant().get_schema()` shows what the robot
declares.

### `add_view` raises

`PortalError.NoRobot` means the robot has not been found yet: call
`find_robot_participant()` first. `PortalError.InvalidView` means the view
names a group or camera the robot lacks, or a `tick` that is not in `include`.

### The robot receives no actions and reports no errors

1. **Is the sender the active operator?** Inactive operators get no error.

   ```python
   print(op.get_active_operator())
   await op.set_active_operator(op.identity)
   ```

2. **Are the actions too old?** The robot drops an action older than its
   group's `max_age_ms`. Check `transport.actions_dropped_stale` on the robot.
   The default is two periods, 66 ms at 30 Hz, tight across regions. See
   [The action deadman](05-tuning.md#the-action-deadman).
3. **Does the robot know the sender?** `robot.get_participants()` must list it. If
   not, look for [`version-mismatch`](#version-mismatch). If it does, look for
   [`schema-mismatch`](#schema-mismatch).
4. **Did the robot register `on_action`,** or does it poll `get_action(group)`?

### Connect fails with a metadata error

```
the role attribute was not set (the token may be missing canUpdateOwnMetadata)
```

Every role sets `lk.portal.role` and `lk.portal.version` on itself at connect.
Add `can_update_own_metadata=True` to the token's grants.

### Connect fails with "the schema was not stored"

Every peer stores its schema in the room as a participant data blob, and the
server refused it. LiveKit Cloud has data blobs on. On a self-hosted
`livekit-server`:

```yaml
# livekit.yaml
enable_participant_data_blob: true
```

### The schema is rejected at construction

`Robot("portal.yaml")` raises `PortalError.Schema` naming the entry at fault:

```
unsupported schema version 1; this build supports version 2
yaml parse error: unknown field `tolerance`, expected one of version, meta, state, action, telemetry, videos, views, rpcs
yaml parse error: error: line 4 column 21: unknown variant `freeze`, expected one of drop, hold, omit
invalid schema: state: mixes groups with bare fields; use one form
```

A yaml written for v0.3 fails this way. See
[Migrating to v0.4](07-migrating-to-v0.4.md) and [Schema](reference/schema.md).

### Time sync never completes

`find_robot_participant()` raises `PortalError.TimeSyncTimeout`. Every peer
syncs to the robot, so start the robot first and give every peer the same E2EE
key and Portal version.

In `get_metrics().time_sync`, a large `uncertainty_us` means a slow link, not a
bug. A steady climb of `samples_rejected` followed by a `resyncs` increment
means the robot's clock moved.

### Latency is higher than RTT suggests

`rtt.rtt_us_p95` is the network round trip only. Loop latency is
`policy.e2e_us_p95`, which is `None` unless you pass `in_reply_to_ts_us`.

- A view is delivered once its slowest stream has caught up. A loop that reads
  only joints should use a view without cameras.
- For frames larger than 640x480, declare `width` and `height` on the camera.
  Without them the encoder is set up for 640x480.

### Frame resolution changes mid-session

libwebrtc is adapting. Under CPU or bandwidth pressure it holds the frame rate
and scales the frame down. Sustained pressure usually means a saturated CPU or a `max_bitrate_kbps` too
low for the resolution and rate.

### Video is black or data does not parse with E2EE on

One peer has no key or a different key. Decryption fails silently, with no
handshake error. Confirm both sides load identical key bytes. See
[E2EE](reference/e2ee.md).

### `ImportError` or `OSError` on import

The native library did not load: no wheel for your platform, or a source
checkout that has not run `bash scripts/build_ffi_python.sh release`.

## Warning tags

### schema

```
[schema] cannot use the schema of robot 'robot': <reason>
[schema] cannot read the schema of 'teleop', listing it with an empty one: <error>
[schema] storing schema 'portal/1f0c…' again failed: <error>
```

The first: the robot is ignored, and `find_robot_participant()` raises
`NoRobot`. Check the robot's yaml with this release's `RobotSchema.parse`, and
that the server has
[data blobs enabled](#connect-fails-with-the-schema-was-not-stored). The second:
an operator or observer is listed with no `meta` and no RPCs. The third is
after a reconnect.

### schema-mismatch

```
[schema-mismatch] ignoring actions from 'teleop': its track 'portal.action.arm' is tagged with schema "portal/aaaa…", this robot's is 'portal/bbbb…'
```

On the robot. The operator found a different robot, or the robot restarted with
a changed yaml. Reconnect the operator so it fetches the current schema.

### version-mismatch

```
[version-mismatch] ignoring 'teleop': it speaks Portal protocol "3", this peer speaks "4"; upgrade both sides to the same release
```

The peer is left out of the rosters: it is never found as the robot, and its
actions, keypoints and `set_active_operator` calls are ignored. Run the same
Portal release on every peer.

### view

```
[view] 'policy' does not fit robot 'robot', removed: <reason>
```

The robot came back with a different schema, and a view this peer added no
longer fits. Add it again with names from `op.get_robot_participant().get_schema()`.

### saturated

```
[saturated] group 'arm': values out of range for their dtype were clamped: angle
```

A value did not fit its dtype and was clamped: 300 sent as a `u8` becomes 255.
`NaN` becomes `0` for integers and `false` for `bool`. Widen the dtype or scale
the value.

### bad-payload

```
[bad-payload] state 'arm' does not fit the schema
[bad-payload] action 'arm' from 'teleop' does not fit the schema
[bad-payload] telemetry from 'teleop' does not fit the schema
[bad-payload] keypoint from 'teleop' is not valid: <error>
```

A payload has the wrong length for its group or a `bool` byte other than 0 or
1, or a keypoint is not a JSON object.
It is dropped. With Portal on both ends this points at mismatched E2EE keys.
With a sender of your own, check it against the
[wire protocol](reference/wire-protocol.md).

### recv-overflow

```
[recv-overflow] 'front' frame processing is behind; dropped 120 frame(s) so far ...
```

Decoded frames arrive faster than they are processed, and the oldest queued
frame is dropped. A slow or blocking `on_video_frame` or `on_observation`
callback is the usual cause. Queue the work or move it to another thread.

### convert-failed

```
[convert-failed] '<track>' skipped N frame(s) that failed to convert to RGB
```

At `error`. Converting a decoded frame to RGB panicked; that frame is skipped
and the video keeps going. This is a Portal bug: please report it with the
panic message logged just before.

### missing-timestamp

```
[missing-timestamp] '<track>' skipped N frame(s) with no user_timestamp; ...
```

A video frame has no capture timestamp and cannot be placed in an observation.
Portal's robot always stamps frames, so this is a publisher built on another
SDK. See the [wire protocol](reference/wire-protocol.md).

### publish-failed, subscribe-failed

```
[publish-failed] data track 'portal.state.arm' was not published: <error>
[subscribe-failed] data track 'portal.state.arm' of 'robot': <error>
```

That group is not sent or does not arrive. A few `publish-failed` lines around
a reconnect are normal. If they persist, check connectivity, the token's TTL
and its `can_publish`, `can_publish_data` and `can_subscribe` grants.

### push-failed

```
[push-failed] frame on 'portal.state.arm' was dropped: <error>
```

At `debug`. A sample was sent faster than its data track ships it, or while
the track was being published. The sample is lost, as any lossy sample can be.

### presence

```
[presence] the active operator was not announced: <error>
```

On the robot: other peers still read the previous active operator. Check
connectivity and the `can_update_own_metadata` grant, then set it again.

### disconnected

```
[disconnected] the connection to the room ended: PARTICIPANT_REMOVED
```

The server or the network ended the connection. The peer is torn down as by
`disconnect()`, `on_disconnected(reason)` fires, and the peer can `connect()`
again. An observer's recording is finished.

### sync-evicted

```
[sync-evicted] 'front' holds over 128 MiB of frames: dropping the oldest, so a view waiting on them may drop or hold a tick
```

Logged once per camera. Frames arrive while a view waits on a slower stream,
and the camera's buffer is full. `sync.frames_evicted` counts them. Give the
view a faster tick, or read the camera in a view of its own.

### sync-restart

```
[sync-restart] 'arm' went back in time by more than 1 s: starting it over on its clock
```

A stream's timestamps jumped back, as when the robot restarts. Only that
stream is cleared. `sync.streams_restarted` counts it.

### playout-delay

```
[playout-delay] zero playout delay not enabled: <error>
```

At `debug`. Something else in the process connected to LiveKit first, so video
is received with the default playout delay.

### callback-panic

```
[callback-panic] the observation callback panicked; delivery continues
```

A callback panicked inside the native library. Delivery continues. An exception
in a Python callback prints its traceback instead.

### Untagged

```
'arm' sent two samples 2000 us apart, closer than its declared rate allows; ...
```

A sender of your own published a group faster than its `rate`. Portal's senders
thin to it.

```
group 'arm' is 1480 bytes per sample; above 1200 it is split across packets, and losing one loses the sample
```

On the robot at construction. Split the group, or use narrower dtypes.

## Next steps

- [Tuning](05-tuning.md). The settings most of these fixes point at.
- [Schema](reference/schema.md). Every key of the robot's yaml.
- [API reference](reference/api.md). Methods, errors and metrics.
