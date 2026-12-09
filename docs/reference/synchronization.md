# Synchronization

Why an observation was delivered, waited for, or dropped. To choose settings,
start with [Tuning](../05-tuning.md).

Views are built on operators and observers. Nothing here runs on the robot.

## The rule

**An observation at time T takes, from each state group and video in its
view, the newest sample stamped at or before T.**

- Every timestamp is on the robot's clock, so the result does not depend on
  how long each stream took to arrive.
- A sample is never consumed. Any number of views read the same streams, each
  at its own rate.
- Each stream keeps at least its newest 128 samples, and as many as arrive
  while a tick of its slowest view waits, up to 16384. A video also keeps at
  most 128 MiB of frames (43 decoded 1080p frames, 14 once read as RGB), and
  always its newest. Frames let go over that budget are counted in
  `sync.frames_evicted`, and a view that still needed them may drop or hold
  its tick.

Streams cannot be paired by arrival: each travels on its own track, video
arrives later than state stamped at the same instant, rates differ, and any
sample may be lost. So a view picks T, then waits just long enough for each
stream to show what it had at T.

## Ticks

A view picks its timestamps from one stream, its **driver**: the one named by
the view's `tick`, or by default the first state group in `include` (the first
video if the view has no state group). If the driver stops, the view stops.

A driver sample stamped `ts` becomes a tick when `ts` is at least 0.8 view
periods after the last tick. T is always the timestamp of a real sample.

| View rate | Driver rate | Ticks at |
|---|---|---|
| 100 | 100 | 100 Hz, every sample |
| 10 | 100 | 12.5 Hz, every eighth sample |
| 10 | 30 | 10 Hz, every third sample |
| 20 | 30 | 15 Hz, every second sample |
| 100 | 10 | 10 Hz, a view cannot tick faster than its driver |

The 0.8 keeps a view at its rate when the driver jitters.

The robot thins with the same test: a state sample or a frame is sent only if
its timestamp is at least 0.8 periods of its group or video after the last
one sent.

## Waiting

At a tick, some streams may not have delivered their sample for T yet. The
view waits for a stream only while its next sample could still be stamped at or
before T. A stream is settled for T when any of these holds:

- Its newest sample is stamped after T.
- Its newest sample is less than 0.8 of its period before T. The sender thins
  to that gap, so the next sample will be stamped after T.
- It is marked stalled.

When every stream in the view is settled, the observation is built and
delivered. Ticks are delivered in order.

**The wait is bounded.** A tick never waits longer than two view periods, and
at least 150 ms, measured on the local clock. When that runs out:

- The tick is built with what is there.
- Every stream it was still waiting for is marked stalled. Later ticks do not
  wait for a stalled stream. The mark clears when the stream delivers again.

So a video that dies delays one tick by the wait budget, not every tick.

**The rate must be honest.** The second test relies on the sender keeping its
gap. A stream that delivers two samples closer than 0.8 of its period is
logged, and views then wait for a newer sample before using one of its samples.
After 30 samples in a row at an honest gap, the stream is trusted again.
Portal's own senders never do this.

## Staleness

Once a tick is settled, each stream's pick is checked against its
`max_age_ms`. A sample is fresh when `T - sample timestamp <= max_age_ms`.
The default is two periods of the group or video.

A stream with no fresh sample falls to its `stall_behavior`:

| `stall_behavior` | Result | `source` |
|---|---|---|
| `drop` | No observation for this tick. | |
| `hold` | The old sample, with its own timestamp. | `Source.HELD` |
| `omit` | Zeros for a group. For a video, a magenta striped placeholder naming the video, at the size of its last frame. | `Source.OMITTED` |

- A fresh sample has `Source.LIVE`.
- `hold` with no sample at all drops the tick. So does `omit` on a video that
  never delivered a frame and declares no `width` and `height`. With a declared
  size, the placeholder is built from it and has `timestamp_us == 0`.
- `sync.observations_dropped` counts every dropped tick, for any of these
  reasons.
- An omitted group that was never heard from has `timestamp_us == 0`.
- The driver is always fresh: T is its own sample.

Staleness is measured in robot time, between two timestamps. Network delay
does not make a sample stale. Only a gap in what the robot sent, or loss, does.

## A worked example

```yaml
state:
  - { group: arm, rate: 100, fields: [...] }
  - { group: base, rate: 10, stall_behavior: hold, fields: [...] }
videos:
  - { name: front, codec: h264, rate: 30 }
views:
  - { name: policy, rate: 10, include: [arm, base, front] }
```

Times in ms on the robot's clock. `arm` is stamped every 10, `base` every 100,
`front` every 33.

| Step | What happens |
|---|---|
| `arm` sample at 1000 arrives | 80 ms or more since the last tick, so T = 1000. `arm` is settled. |
| `base` newest is 950 | 950 + 80 > 1000, so the next one is after T. Settled, pick 950. |
| `front` newest is 933 | 933 + 26 < 1000, so a frame at 966 or 1000 may still come. Wait. |
| `front` frame 966 arrives | 966 + 26 < 1000. Still waiting. |
| `front` frame 1000 arrives | Settled, pick 1000. |
| Build | `arm` 1000, `base` 950 (age 50, limit 200), `front` 1000 (age 0, limit 66). All live. Deliver. |

If `front` stops, the tick at T = 1000 waits out the budget (200 ms, two view
periods), then the newest frame is too old and the tick is dropped, since
`front` is `drop`. `front` is now marked stalled, so the next ticks are dropped
without waiting. If `base` stops instead, observations continue with the last
`base` sample marked `Source.HELD`.

## Raw streams

Views are optional. `on_state`, after `set_raw_state(True)`, and
`on_video_frame` deliver every sample as it arrives, with no waiting and no
staleness check. A recording is built from these, not from observations, so
view settings never change what is recorded.

`views: []` in the schema turns observations off entirely.

## Recordings

`livekit_portal_core::as_of` applies the same rules to recorded streams. Given
the schema, a view and each stream's sample timestamps, it returns one row per
tick, with the index of the sample each stream contributes, or `Held(index)`,
or `Omitted`. Dropped ticks have no row. Samples count as arriving the moment
they were stamped, so a tick waits only for a stream that stopped, and only
for its wait budget in recorded time.

## Reconnects

When the link to the robot is restored after a drop, every stream's samples
are cleared and views start again from the next samples.

A stream whose timestamps go back by more than a second, as when the robot
restarts its clock, starts over alone: its samples are cleared, and so is the
last tick of each view it drives. Other streams keep theirs.
`sync.streams_restarted` counts it, and it is logged as `[sync-restart]`.

## Where the code lives

`livekit-portal-core/src/sync.rs` holds streams, views, ticks, waiting and
staleness, and `placeholder.rs` the `omit` image. The core takes time as an
input and does no I/O, so its tests run without a network.

The `sync` counters are in [Metrics](api.md#metrics).
