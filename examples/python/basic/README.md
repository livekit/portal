# Basic example

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="../../../docs/images/example-basic-dark.svg">
  <img alt="robot.py streams video and state into a LiveKit room; teleoperator.py takes control and sends actions back; observer.py records every track." src="../../../docs/images/example-basic-light.svg" width="100%">
</picture>

Stream synthetic video and arm state, send actions, and record a session. No
hardware required.

| Script | Role |
|---|---|
| `robot.py` | Owns the schema. Streams video and state, and executes actions from the active operator. |
| `teleoperator.py` | Finds the robot, takes control, reads observations, and sends actions. |
| `observer.py` | Records a Rerun archive and marks takes with keypoints. |

All three connect to the same room. Only the robot loads `portal.yaml`. Portal
stores it in the room, and the other two fetch it with `find_robot_participant()`.

## Requirements

- Python 3.12 and [`uv`](https://docs.astral.sh/uv/)
- A LiveKit server with [participant data blobs enabled](../../../docs/01-quickstart.md#prerequisites):
  [LiveKit Cloud](https://cloud.livekit.io) or a local `livekit-server --dev`.
- The Portal native library, built once at the repo root:
  `bash scripts/build_ffi_python.sh`

## Run

From this directory, copy `.env.example`, set your LiveKit URL and credentials,
and install dependencies:

```bash
cp .env.example .env
uv sync
```

Run each role in a separate terminal:

```bash
uv run robot.py           # terminal 1
uv run teleoperator.py    # terminal 2
uv run observer.py        # terminal 3, optional
```

Start the robot first. The other two wait up to 10 seconds for it.

Each role exits after `PORTAL_DURATION_SECONDS`. The observer prints the archive
path. Open it with `rerun <path>` and select `robot_time` to view frames, state,
and actions. Take markers appear under `keypoints/`.

## What you should see

```
[robot] in control: teleoperator
[robot] teleoperator says: hello
[robot] action from teleoperator: {'j1': 0.82, 'j2': 0.57, 'j3': 0.10, 'gripper': True}
[robot] e2e_p95=28.4ms
[teleoperator] found robot: views ['teleop', 'policy'], rpcs ['say']
[teleoperator] 320x240 frame, state {'j1': 0.88, 'j2': 0.48, 'j3': 0.11, 'gripper': False, 'mode': 1}
[teleoperator] rtt_p95=1.6ms
[observer] recording {'task_description': 'take 0'}
[observer] idle {}
```

If no data arrives, check that the token includes `can_update_own_metadata`.
See [Troubleshooting](../../../docs/06-troubleshooting.md#nothing-is-arriving).

## API usage

- **Robot:** Builds `Robot("portal.yaml")` and declares the `say` RPC with
  `@robot.rpc`; Portal adds it to the schema it stores. Calls `send_state` once per tick with every field. Portal
  splits the fields into groups and sends `arm` at 30 Hz and `status` at 1 Hz.
  Reads the active operator's latest `arm` action with `get_action("arm")`,
  which is `None` once it is older than its `max_age_ms`.
- **Teleoperator:** Takes no schema. Reads the views and action fields from
  `robot.get_schema()`, claims control with `set_active_operator`, calls
  `say` with `robot.call`, reads the
  `teleop` view with `get_observation()`, and calls `send_action`. Passes
  `in_reply_to_ts_us` to enable end-to-end latency measurement.
- **Observer:** Records with `record_to(RrdSink(...))`,
  and marks takes with `send_keypoint`. See
  [Data recording](../../../docs/04-recording.md).

The schema also declares a `policy` view: the arm and the camera at 10 Hz,
without `status`. Read it with `get_observation("policy")`.

`_common.py` handles settings, tokens, synthetic frames, pacing, and
[metrics](../../../docs/reference/api.md#metrics) output.

## Configuration

Set connection details and runtime options in `.env`.

| Variable | Default | Purpose |
|---|---|---|
| `LIVEKIT_URL` | none | Required. Server URL, e.g. `ws://localhost:7880`. |
| `LIVEKIT_API_KEY` | none | Required. |
| `LIVEKIT_API_SECRET` | none | Required. |
| `LIVEKIT_ROOM` | none | Required. Room shared by every role; `.env.example` uses `portal-demo`. |
| `PORTAL_DURATION_SECONDS` | `30` | How long each role runs. |
| `PORTAL_TAKE_SECONDS` | `5` | Length of each take the observer marks. |
| `PORTAL_RECORDING_DIR` | `data/sessions` | Where the observer writes `.rrd` archives. |

Set groups, rates, cameras and views in `portal.yaml`, and RPCs in
`robot.py`. See [Schema](../../../docs/reference/schema.md).

## Related examples and docs

- [Quickstart](../../../docs/01-quickstart.md)
- [Concepts](../../../docs/02-concepts.md)
- [SO-101 hardware teleoperation](../so101)
- [Latency benchmark](../benchmark)
