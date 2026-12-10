# Quickstart

Build a control loop from a schema and two Python scripts. `portal.yaml`
describes the robot. `robot.py` publishes synthetic camera frames and joint
state. `operator_app.py` finds the robot, receives observations and sends
actions back. Everything runs on your machine, with no physical robot.

To run a finished version instead, use the
[basic example](../examples/python/basic/).

Looking something up? [API](reference/api.md) ·
[Schema](reference/schema.md) ·
[Synchronization](reference/synchronization.md) ·
[all reference pages](#reference)

## Prerequisites

- **Python 3.10 or newer** on Linux x86\_64 or aarch64 (glibc 2.35 or newer)
  or macOS Apple Silicon. Anything else needs a [source build](#build-from-source).
- **A LiveKit server with participant data blobs enabled.** Every peer stores
  its schema in the room as a data blob. LiveKit Cloud has it on. On a
  self-hosted server, turn it on:

  ```yaml
  # livekit.yaml
  enable_participant_data_blob: true
  ```

  ```bash
  livekit-server --dev --config livekit.yaml
  ```

- **Credentials**, from LiveKit Cloud or your dev server (shown below).

## Install

```bash
pip install livekit-portal livekit-api numpy    # or: uv add ...
```

`livekit-api` mints the access tokens and `numpy` carries the frames.

```bash
export LIVEKIT_URL="ws://localhost:7880"
export LIVEKIT_API_KEY="devkey"
export LIVEKIT_API_SECRET="secret"
```

## Create tokens

Every script needs a token for the same room. Save this as `portal_token.py`.
Do not name your files `token.py` or `operator.py`: they shadow standard
library modules.

```python
# portal_token.py
import datetime
import os

from livekit import api

ROOM = "portal-quickstart"


def mint(identity: str) -> str:
    grants = api.VideoGrants(
        room_join=True,
        room=ROOM,
        can_publish=True,
        can_subscribe=True,
        # Required: every peer announces its role in its participant attributes.
        can_update_own_metadata=True,
    )
    return (
        api.AccessToken(os.environ["LIVEKIT_API_KEY"], os.environ["LIVEKIT_API_SECRET"])
        .with_identity(identity)
        .with_grants(grants)
        # A small playout delay keeps video latency low.
        .with_room_config(api.RoomConfiguration(name=ROOM, min_playout_delay=0, max_playout_delay=1))
        .with_ttl(datetime.timedelta(hours=6))
        .to_jwt()
    )
```

Identities are unique within a room. In production, mint tokens on a server.

## Write the schema

The schema is the robot's yaml: what it publishes, what it accepts, and how
often. Only the robot loads it. Operators and observers fetch it from the room.
Save it as `portal.yaml`.

```yaml
# portal.yaml
version: 2
meta: { description: "Quickstart arm with one camera" }

state:                       # what the robot publishes
  - group: arm
    rate: 30
    fields:
      - { name: j1, dtype: f32, meta: { unit: rad } }
      - { name: j2, dtype: f32, meta: { unit: rad } }
      - { name: gripper, dtype: bool }

action:                      # what the robot accepts
  - group: arm
    rate: 30
    max_age_ms: 500          # an older action is not executed
    fields:
      - { name: j1, dtype: f32 }
      - { name: j2, dtype: f32 }
      - { name: gripper, dtype: bool }

videos:
  - { name: cam1, codec: h264, rate: 30, width: 320, height: 240 }

views:                       # an observation a consumer can ask for
  - { name: policy, rate: 10, include: [arm, cam1] }
```

## Write the robot

This runs next to the hardware. Save it as `robot.py`.

```python
# robot.py
import asyncio
import math
import os

import numpy as np
from livekit.portal import Robot

from portal_token import mint

RATE = 30
WIDTH, HEIGHT = 320, 240


def make_frame(phase: float) -> np.ndarray:
    """A moving gradient: (H, W, 3) uint8 RGB, with even width and height."""
    x = np.arange(WIDTH, dtype=np.float32) / WIDTH
    red = np.broadcast_to((0.5 + 0.5 * np.sin(2 * math.pi * (x + phase))) * 255, (HEIGHT, WIDTH))
    rest = np.full((HEIGHT, WIDTH, 2), 128, dtype=np.float32)
    return np.dstack([red, rest]).astype(np.uint8)


async def main() -> None:
    robot = Robot("portal.yaml")

    # Only the active operator's actions reach this callback.
    robot.on_action(lambda action: print(f"[robot] action from {action.sender}: {action.values}"))

    # RPCs are declared in code before connect, and added to the stored schema.
    @robot.rpc
    def home() -> str:
        """Move every joint to its home position."""
        return "homed"

    await robot.connect(os.environ["LIVEKIT_URL"], mint("robot"))

    try:
        for i in range(RATE * 60):
            phase = i / RATE
            ts = robot.get_time_us()   # one timestamp for the frame and the state read with it
            robot.send_video_frame("cam1", make_frame(phase), timestamp_us=ts)
            robot.send_state(
                {"j1": math.sin(phase), "j2": math.cos(phase), "gripper": int(phase) % 2 == 0},
                timestamp_us=ts)
            await asyncio.sleep(1 / RATE)
    finally:
        await robot.disconnect()


if __name__ == "__main__":
    asyncio.run(main())
```

## Write the operator

This runs wherever your policy or teleoperation UI lives. It needs no yaml.
Save it as `operator_app.py`.

```python
# operator_app.py
import asyncio
import os

from livekit.portal import Operator, frame_bytes_to_numpy_rgb

from portal_token import mint


async def main() -> None:
    op = Operator()
    seen = 0

    def on_observation(obs) -> None:
        nonlocal seen
        seen += 1
        frame = obs.frames["cam1"]
        rgb = frame_bytes_to_numpy_rgb(frame.data, frame.width, frame.height)
        if seen % 10 == 0:
            print(f"[operator] obs #{seen} frame={rgb.shape} state={obs.state}")

        # Your policy goes here. This one mirrors the state back.
        op.send_action(dict(obs.state), in_reply_to_ts_us=obs.timestamp_us)

    op.on_observation(on_observation, view="policy")

    await op.connect(os.environ["LIVEKIT_URL"], mint("policy-v1"))

    # Waits for the robot, its schema and the first sync with its clock.
    robot = await op.find_robot_participant()
    print(f"[operator] found {robot.identity}: {robot.get_schema().meta['description']}")

    # The robot drops every action until an operator holds control. Forgetting
    # this is the most common first-run mistake.
    await op.set_active_operator(op.identity)

    print("[operator] home ->", await robot.call("home"))

    try:
        await asyncio.sleep(60)
    finally:
        await op.disconnect()


if __name__ == "__main__":
    asyncio.run(main())
```

## Run it

Two terminals in the same directory. Start the robot first.

```bash
python robot.py           # terminal 1
python operator_app.py    # terminal 2
```

The operator prints an observation about once a second:

```
[operator] found robot: Quickstart arm with one camera
[operator] home -> homed
[operator] obs #10 frame=(240, 320, 3) state={'j1': 0.84, 'j2': 0.54, 'gripper': True}
```

If nothing prints, see [Troubleshooting](06-troubleshooting.md).

## What happened

- The robot stored `portal.yaml` in the room and published one data track for
  the `arm` group and one video track for `cam1`, each sample stamped on its
  clock.
- The operator fetched the schema, synced to the robot's clock and built the
  `policy` view: 10 times a second, the newest `arm` sample and `cam1` frame
  at or before the observation's timestamp.
- Actions went back on the operator's data track. The robot runs only the
  active operator's, and only while they are younger than `max_age_ms`.

## Build from source

Needed when there is no wheel for your platform, or when you change the Rust
core. You need a [Rust toolchain](https://rustup.rs/) and
[uv](https://docs.astral.sh/uv/). On Linux you also need clang 21 or newer as
`CC` and `CXX`; `.github/scripts/install-clang.sh` installs one.

```bash
git clone https://github.com/livekit/portal.git
cd portal
bash scripts/build_ffi_python.sh release
cd python && uv sync
```

`uv sync` sets up the whole workspace, which needs Python 3.12 for the LeRobot
plugins. On Python 3.10 or 3.11, run `pip install -e packages/livekit-portal`
in `python/` instead. Rerun the build script whenever the Rust code changes.

## Next steps

- [Concepts](02-concepts.md). Roles, groups and views, control and RPC.
- [Control handoffs](03-control-handoffs.md). Add a human who can take over.
- [Recording](04-recording.md). Record the session and build a dataset.
- [Examples](../examples/python/). `basic` (this guide plus a recorder),
  `so101` (real arms) and `benchmark` (latency on your network).

### Reference

- [API](reference/api.md). Every class, method and callback.
- [Schema](reference/schema.md). Every key of `portal.yaml`.
- [Synchronization](reference/synchronization.md). How a view is built.
- [Wire protocol](reference/wire-protocol.md). Tracks and payloads.
- [E2EE](reference/e2ee.md). What end-to-end encryption covers.
- [LeRobot](reference/lerobot.md). Use Portal from a LeRobot app.
