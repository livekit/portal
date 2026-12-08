# Recording

In this tutorial you record the quickstart robot and its operator, inspect the
session in [Rerun](https://rerun.io), then turn a 10-second episode into a
LeRobot dataset. An `Observer` does the recording. It receives every stream and
never drives the robot.

You don't need hardware. The dataset holds synthetic observations and actions,
enough to check the workflow before you collect real demonstrations.

## Before you start

Complete the [quickstart](01-quickstart.md) and keep `portal_token.py`,
`portal.yaml`, `robot.py` and `operator_app.py` in one directory. If they stop
after a minute, raise their run time so they outlive the recording.

Install the recording and conversion extras. Conversion needs Python 3.12,
because lerobot does.

```bash
pip install 'livekit-portal[rerun,lerobot]'
```

## 1. Write the recorder

Save this as `record_episode.py`. It finds the robot, records to an `.rrd`
archive, and marks a 10-second episode with two keypoints when you press Enter.

```python
# record_episode.py
import asyncio
import os

from livekit.portal import Observer
from livekit.portal.recording import RrdSink

from portal_token import mint


async def main() -> None:
    obs = Observer(action_subscription="active")   # the actions the robot executes
    await obs.connect(os.environ["LIVEKIT_URL"], mint("recorder"))
    # A recording opens with the robot's schema and runs on its clock.
    await obs.find_robot_participant()

    sink = RrdSink("data/sessions")
    obs.record_to(sink)
    print(f"[recorder] archive: {sink.path}")
    try:
        await asyncio.to_thread(input, "Press Enter to record a 10 second episode. ")
        await obs.send_keypoint("recording", {"task_description": "mirror the arm"})
        await asyncio.sleep(10)
        await obs.send_keypoint("idle")
        await asyncio.sleep(1)   # let the last samples arrive
    finally:
        await obs.disconnect()   # writes what is queued, then closes the file
    print(f"[recorder] open with: rerun {sink.path}")


if __name__ == "__main__":
    asyncio.run(main())
```

## 2. Record an episode

```bash
python robot.py             # terminal 1
python operator_app.py      # terminal 2, wait for "[robot] action from ..."
python record_episode.py    # terminal 3
```

Wait a few seconds after the recorder prints its archive path, so video has
arrived, then press Enter. Keep the path it prints for the next steps.

## 3. Inspect the archive

```bash
rerun <archive.rrd>
```

Select the `robot_time` timeline:

- `observation/cam1` shows the moving test pattern.
- `observation/j1` shows the synthetic joint state.
- `action/policy-v1/j1` shows the operator's answer to that state.
- `keypoints/recording` and `keypoints/idle` bound the episode.

The quickstart operator mirrors the state, so between the two keypoints the
joint state and the action match. If actions are missing, the operator did not
claim control.

## 4. Convert the episode

Preview first, then write the dataset:

```bash
livekit-portal convert <archive.rrd> --output lerobotv3 --dry-run
livekit-portal convert <archive.rrd> --output lerobotv3 --repo-id local/portal-tutorial
```

The dry run should report one episode, the view it reads, camera `cam1` and the
operator as sender. The dataset is written to `data/local/portal-tutorial` and
is not uploaded. `meta/info.json` there should list one episode and a nonzero
frame count.

Keep the archive. A dataset is derived from it, and you can derive another one
with a different view, rate or episode split without recording again.

## Record a human correction

Run the recorder alongside the [control handoff](03-control-handoffs.md).
With `"active"` the archive holds the policy's actions, then the human's, then
the policy's again. To also keep what the policy predicted while the human
drove:

```python
obs = Observer(action_subscription="all")   # inactive actions are tagged active=False
```

The converter still takes active actions by default. Pass `--sender human` to
build a dataset from the human's actions only.

## What is recorded

| Stream | Recorded |
|---|---|
| State | Every sample of every group, whatever the views read. |
| Video | Every frame of every camera in the schema. |
| Actions | Per `action_subscription`: `"none"` (default), `"active"` or `"all"`. |
| Keypoints, telemetry | Everything in the room. |
| Metrics | A `get_metrics()` snapshot every `metrics_interval_s`. |

A recording holds raw samples, each with its own timestamp, not observations.
Alignment happens at conversion.

- **Find the robot before `record_to`.** Every row is then on the robot's clock.
- **`disconnect()` finishes the recording.** `stop_recording()` does the same
  without leaving the room, so one observer can write several archives in a row.
- **One sink at a time.** `record_to` while already recording raises.
- **`RrdSink(directory, jpeg_quality=95)`.** `jpeg_quality=0` stores frames
  uncompressed: about 28 MB/s for a 640x480 camera at 30 fps.
- **Only video is dropped under backpressure.** Past `max_queued_frames` waiting
  frames (default 64), new frames are dropped and counted in
  `get_metrics().observer.frames_dropped`. State, actions and keypoints never are.

### The archive

Two timelines, both on the robot's clock:

| Entity | `robot_time` | `action_time` |
|---|---|---|
| `observation/<field>` | state timestamp | |
| `observation/<track>` | frame timestamp (JPEG, or raw) | |
| `action/<sender>/<field>`, `action/<sender>/active` | `in_reply_to_ts_us`, else the action's own timestamp | action timestamp |
| `keypoints/<type>` | keypoint timestamp (`payload` as JSON, `sender`) | |
| `telemetry/<sender>/<field>` | telemetry timestamp. A `/` in the field name nests further | |
| `recorder/frames_dropped/<track>` | timestamp of a frame the recorder dropped | |
| `metrics/*` | observer's `get_time_us()` | |
| `portal/schema` | static: field order and dtypes, groups, tracks, time sync source, the robot's yaml | |

- **`robot_time` places an action at the observation it answered.**
- **`action_time` keeps every action.** Rerun keeps one value per entity per
  timestamp, so two actions answering one observation would overwrite each
  other on `robot_time` alone.
- **State fields are flat.** Field names are unique across state groups, so
  `observation/<field>` has no group in its path.
- **`active` is control status**, 1 when the sender was active at the recorder.
  It does not confirm the hardware executed the action.
- **`portal/schema` holds field order** and the robot's yaml, under
  `robot_schema`. Rerun entities are independent, so nothing else records it.

## Converting

`livekit-portal convert` takes `.rrd` files, directories of them (not
recursive), or both, and writes one dataset. The archives must share state
fields, action fields and cameras, or the converter refuses.

The converter is a starting convention. For your own pipeline, read the
archives with Rerun's reader or the [Python API](#from-python).

### How rows are built

The converter reads an archive as one view, and each observation of that view
is one row. It is the rule a live view follows, so a row holds what
`get_observation` would have returned.

- **`--view` picks the rows.** It names a view from the robot's schema, and
  defaults to the first. The view's `tick` stream times the rows, no closer
  together than the view's `rate`. To tick by something the schema has no
  view for, pass a state group or camera name instead: the row then holds
  every group and camera, one per sample of that stream.
- **Every other stream is taken as of the row's time**: the newest sample of
  each state group and camera in the view, at or before it.
- **The action is the newest one answering an observation at or before the
  row**, per action group. An action with no `in_reply_to` counts by its own
  timestamp. Of several answering the same observation, the last sent wins.
  A policy slower than the view repeats its action across rows.
- **A row is skipped if any sample is missing or too old.** Each stream is
  bounded by its own `max_age_ms`. `--max-stale-ms` sets one bound for all of
  them; `0` requires exact timestamps. `stall_behavior` is not applied: a
  stale stream drops the row.
- **By default, rows use actions marked active at the recorder.**
  `--sender NAME` selects one sender's actions regardless of control status.
- **A group's sample is the fields stamped together**, in one `send_state` or
  `send_action` call.
- **Field order comes from `portal/schema`**, never from the entity names.

`--fps` defaults to the view's rate, or its tick stream's when that is lower.
LeRobot assigns timestamps from row indices and this rate, so skipped rows
leave no timing gap in the output.

### Episodes and keypoints

The converter finds episodes in the keypoints recorded with the session. Any
peer can send them.

| Type | Payload | Meaning |
|---|---|---|
| `recording` | `{"task_description": "pick up the cube"}`, optional | Opens an episode. The task becomes the episode's LeRobot task. |
| `idle` | none | Closes the open episode and keeps it. |
| `discard` | none | Closes the open episode and drops it. |

- An episode is the span of `robot_time` between its keypoints. Keypoints
  select data. They don't start or stop the archive writer.
- A second `recording` closes the open episode and opens a new one.
- An episode still open when the archive ends is dropped.
- An archive with no start keypoint is one episode.
- Other keypoint types are recorded and ignored by the converter.

### Options

| Flag | Default | Purpose |
|---|---|---|
| `--output` | required | Dataset format. `lerobotv3` is the only one today. |
| `--view` | the robot's first view | The view whose observations become rows, or a state group or camera to tick every stream by. |
| `--fps` | the view's rate | Dataset fps. |
| `--episode-start`, `--episode-end` | `recording`, `idle` | Keypoint types that bound an episode. |
| `--episode-discard` | `discard` | Keypoint type that ends an episode and drops it. |
| `--task` | `""` | Task for an episode whose keypoint has no `task_description`. |
| `--sender` | the active one | Take this sender's actions instead. |
| `--max-stale-ms` | each stream's `max_age_ms` | How old any sample may be and still go into a row. |
| `--dry-run` | | Report what each archive holds and write nothing. |

With `--output lerobotv3`:

| Flag | Default | Purpose |
|---|---|---|
| `--repo-id` | `local/portal` | Dataset id, `<user>/<name>`. |
| `--root` | `data/<repo-id>` | Where the dataset is written. |
| `--push` | off | Push to the Hugging Face Hub as `--repo-id` when done. |
| `--private` | off | With `--push`, create a private repo. |
| `--overwrite` | off | Replace a non-empty `--root`. Without it the converter refuses. |
| `--robot-type` | `livekit_portal` | `robot_type` in the dataset's metadata. |
| `--image-writer-threads` | `4` | Encoder threads. Use `1` if a run aborts with a libdispatch semaphore error on macOS. |

The dataset has `observation.state` and `action` as `float32` vectors named
after the schema fields, and one `observation.images.<camera>` video per
camera. State and cameras are those of the view.

### From Python

```python
from livekit.portal.convert import EpisodeRule, Selection, read_archive

archive = read_archive("data/sessions/lab-20260101T120000.rrd", view="policy")
for episode in archive.episodes(EpisodeRule()):
    for row in archive.rows(episode, Selection(max_stale_us=100_000)):
        row.state, row.action, row.frames   # frames: (H, W, 3) uint8 RGB per camera
```

`Selection()` bounds each stream by its own `max_age_ms`. `row.timestamp_us`
is the observation's timestamp and `row.action_timestamp_us` the action's send
time. `archive.keypoints` holds every keypoint, for episode rules of your own.

To add an output format, write a class with `name`, `help`,
`add_arguments(group)` and `from_args(args)` returning a writer with
`open(spec)`, `write_episode(episode, rows)` and `close()`, and register it in
`OUTPUTS` in `livekit/portal/convert/__init__.py`. See `_lerobot.py`.

## Writing a sink

A sink is any object with these methods. `Sink` is a `Protocol`, so there is
nothing to inherit.

```python
from livekit.portal.recording import SessionInfo, Sink


class MySink:
    def open(self, session: SessionInfo) -> None: ...
    def write_state(self, state) -> None: ...
    def write_frame(self, track, frame) -> None: ...
    def write_frame_dropped(self, track, timestamp_us) -> None: ...   # optional
    def write_action(self, action) -> None: ...
    def write_keypoint(self, keypoint) -> None: ...
    def write_telemetry(self, telemetry) -> None: ...   # optional
    def write_metrics(self, metrics) -> None: ...
    def close(self) -> None: ...
```

| Call | Argument | Fields |
|---|---|---|
| `open` | `SessionInfo` | `session` (the room name), `identity`, `schema` (a `RobotSchema`), `raw_schema` (the robot's yaml), `time_sync_source`, `started_at_us`, `get_time_us` |
| `write_state` | `State` | `group`, `values`, `timestamp_us`. One call per group sample |
| `write_frame` | `str`, `VideoFrameData` | `width`, `height`, `data` (RGB24 `bytes`), `timestamp_us` |
| `write_action` | `Action` | `group`, `values`, `timestamp_us`, `sender`, `active`, `in_reply_to_ts_us` |
| `write_keypoint` | `Keypoint` | `type`, `payload` (a `dict`), `timestamp_us`, `sender` |
| `write_telemetry` | `Telemetry` | `values`, `timestamp_us`, `sender` |
| `write_metrics` | `PortalMetrics` | a `get_metrics()` snapshot |

- **Timestamps are microseconds on the robot's clock.**
- **Take field order from `session.schema`**, not from the `values` dicts.
- **`open` runs inside `record_to`.** What it raises, `record_to` raises, and
  nothing is recorded.
- **Every other call runs on one writer thread**, in the order the observer
  heard it, with `close` last and exactly once. No locking is needed.
- **A write that raises loses that record, not the recording.** The first
  failure of each kind is logged, later ones are counted.
- **Keep `close` to flushing.** `disconnect()` waits for it. Upload afterwards.
- **Python only.** The Rust crate gives the same streams through its callbacks.

To write two formats at once, wrap two sinks in one that forwards each call.

## Next steps

- [Tuning](05-tuning.md). Rates, `max_age_ms` and views, which also shape rows.
- [API reference](reference/api.md). `Observer`, `record_to` and keypoints.
- [Synchronization](reference/synchronization.md). The rule a view and a row
  follow.
