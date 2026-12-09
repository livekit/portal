# Tuning

Four settings shape what a consumer receives. All of them live in the robot's
[schema](reference/schema.md).

| Setting | On | Controls |
|---|---|---|
| `rate` | group, camera, view | How often a group or camera is sent, and how often a view produces an observation. |
| `max_age_ms` | group, camera | How old a sample may be in an observation. On an action group, the deadman. |
| `stall_behavior` | state group, camera | What a view does with a sample past `max_age_ms`: `drop`, `hold` or `omit`. |
| `views` | schema, or `add_view` | Which groups and cameras an observation holds, and what times it. |

```yaml
state:
  - group: arm
    rate: 100
  - group: base
    rate: 10
    max_age_ms: 300            # default: two periods (200 ms here)
    stall_behavior: hold       # default: drop

action:
  - group: arm
    rate: 30
    max_age_ms: 200            # the robot does not execute an older action

videos:
  - { name: front, codec: h264, rate: 30, width: 640, height: 480 }
  - { name: wrist, codec: h264, rate: 15, stall_behavior: omit }

views:
  - { name: balance, rate: 100, include: [arm] }
  - { name: policy, rate: 10, include: [arm, base, front, wrist], tick: front }
```

## Rates

`rate` is samples per second. It defaults to 30 on a group and a camera, and is
required on a view. Declare the rate the data changes at: higher costs
bandwidth, lower makes every consumer's copy older.

| Group | Typical rate |
|---|---|
| Joints for a balance or impedance loop | 100 Hz and up |
| Joints for a policy or teleoperation | 30 to 50 Hz |
| A mobile base, a gripper | 10 to 30 Hz |
| Battery, IO, mode | 1 Hz |

**The sender thins to the declared rate.** A sample goes out only if it is at
least 0.8 periods after the last one sent.

| If | Then |
|---|---|
| You call `send_state` or `send_video_frame` every control tick | Fine. A 10 Hz group fed at 100 Hz goes out at 10 to 12.5 Hz. |
| Your loop runs at the declared rate with up to 20% jitter | Every sample is kept. |
| Your loop is slower than the declared rate | It sends at the loop's rate. Nothing is repeated. |
| A policy answers observations unevenly | One answer per observation still goes out: an action with `in_reply_to_ts_us` is spaced by the observation it answers. A second answer to the same observation is skipped. |
| An action has no `in_reply_to_ts_us` | It is spaced by its own timestamp, like state. |

## Views

A view produces an observation at time T from the newest sample of each group
and camera stamped at or before T. T is the timestamp of a sample of the
view's **tick** stream, thinned to the view's `rate`.

| If | Then |
|---|---|
| You set nothing | The view ticks on the first state group in `include`, or the first camera if it has no group. |
| The consumer reacts to a camera | Name it: `tick: front`. It must be in `include`. |
| The tick stream stops | The view stops. Tick on a stream you trust to keep flowing. |
| The view's rate is above the tick stream's | It ticks at the stream's rate. A view cannot tick faster than its stream. |
| A fast loop reads only joints | Give it its own view without cameras. An observation is delivered once its slowest stream has caught up, and video is the slowest. |
| A consumer needs a view the schema lacks | `op.add_view("preview", rate=5, include=["front"], tick="front")`, after the robot is found. It is for that peer only. |
| You want raw callbacks only | `views: []`. Peers call `set_raw_state(True)` and read `on_state` and `on_video_frame`. |

Views share streams and never consume samples, so one process can read several:

```python
op.on_observation(balance_step, view="balance")
op.on_observation(policy_step, view="policy")
```

## `max_age_ms`

How old a sample may be, from the observation's timestamp T back to the
sample's own timestamp. The default is two periods of the group or camera.

| Pick | When |
|---|---|
| The default | The stream is sent steadily at its rate. |
| Larger | The value changes slowly and an old one is still true: a mode, a battery level. |
| Smaller, down to one period | A stale value is dangerous. Expect drops from ordinary jitter below two periods. |

It is not a wait. A view waits for a sample only while one could still be on
its way, at most two view periods (150 ms at least). See
[Synchronization](reference/synchronization.md).

### The action deadman

On an action group, `max_age_ms` is how long an action stays valid on the
robot, on the robot's clock. An older action is dropped on arrival and counted
in `transport.actions_dropped_stale`, and `robot.get_action(group)` returns
`None` once the group's newest action is that old (`get_actions()` leaves the
group out). Treat that as stop.

Set it above the link's one-way delay plus jitter plus one action period. The
default, two periods, is 66 ms at 30 Hz: enough on a local network, too tight
across regions.

## `stall_behavior`

What a view does when a stream's newest sample at or before T is older than
`max_age_ms`. It is set per state group and per camera, and is rejected on an
action group.

| | The view delivers | `source` |
|---|---|---|
| `drop` (default) | Nothing for that tick. `sync.observations_dropped` counts it. | |
| `hold` | The old sample, with its own timestamp. | `Source.HELD` |
| `omit` | The observation without it: zeros for a group, a striped placeholder naming the camera for a camera. The key stays. | `Source.OMITTED` |

| Your situation | Pick |
|---|---|
| A policy depends on the stream | `drop`. No observation beats a confidently wrong one. |
| The value is slow and an old one is fine | `hold`, usually with a larger `max_age_ms`. |
| A teleop viewer with several cameras | `omit` on each camera, so one dead camera does not blank the others. |

- **Declare `width` and `height` on a camera with `omit`.** The placeholder
  needs a size. Without them it takes the size of the last frame, and a camera
  never heard from drops the tick.
- **`hold` needs a sample to hold.** Until the stream has delivered once, the
  tick is dropped.
- **A stream never heard from has `timestamp_us == 0`** when omitted.
- **Check `source` before trusting a value**: anything but `Source.LIVE` is not
  a measurement of this moment.
- **Recording ignores it.** A recording holds raw samples. `convert` applies it
  when it builds rows.

## Check what is happening

| Compare, from `peer.get_metrics()` | Tells you |
|---|---|
| `sync.observations_emitted` per second against the view rates | Whether views tick as declared. |
| `sync.observations_dropped` against `observations_emitted` | How often a `drop` stream was stale. |
| `sync.held_observations_emitted` rising | A `hold` stream has gone quiet. |
| `sync.frames_omitted[camera]` rising | That camera is silent. |
| `sync.frames_evicted[camera]` rising | Frames arrive faster than a view can use them, past the 128 MiB a camera may hold. |
| `sync.sample_age_us_p95` against `max_age_ms` | How close live samples run to the limit. |
| `transport.states_received` (operator) against `states_sent` (robot) | Whether state is lost in transport. |
| `transport.actions_dropped_stale` (robot) | Whether the deadman is tighter than the link. |

Drops with received roughly equal to sent mean `max_age_ms` is too tight for
the stream's real rate, or the robot's loop misses the declared rate. Received
well below sent means the network or the encoder.

## Next steps

- [Schema](reference/schema.md). Where each key goes.
- [Metrics](reference/api.md#metrics). Every counter.
- [Troubleshooting](06-troubleshooting.md). Symptoms and warning tags.
