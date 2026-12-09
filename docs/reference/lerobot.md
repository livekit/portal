# lerobot plugins

If your application already uses [LeRobot](https://github.com/huggingface/lerobot),
these plugins let you access a remote robot through LeRobot's device interfaces.
The robot side turns the device's feature definitions into a Portal
[schema](schema.md). The operator side reads that schema from the room.

Install the plugin for each host:

| Package | Runs on | What it wraps | What it presents |
|---|---|---|---|
| `lerobot-teleoperator-livekit` | the robot host | your local lerobot `Robot` | a `Teleoperator` fed by the remote operator |
| `lerobot-robot-livekit` | the operator host | nothing, or your local `Teleoperator` | the remote physical robot, as a local `Robot` |

The naming inverts on purpose: each host gets the half it is missing.

## Install

```bash
pip install lerobot-teleoperator-livekit   # robot host
pip install lerobot-robot-livekit          # operator host
```

Both pull in `livekit-portal` and need **Python 3.12 or newer**, because
lerobot does. From the source tree, run `bash scripts/build_ffi_python.sh
release`, then `uv sync` in `python/`.

## Minting tokens

Mint one JWT per side on the same room name, with unique identities.

```python
from livekit import api


def mint(identity: str, room: str, api_key: str, api_secret: str) -> str:
    grants = api.VideoGrants(
        room_join=True, room=room, can_publish=True, can_subscribe=True,
        can_update_own_metadata=True,   # required: a peer sets its role attribute on connect
    )
    return api.AccessToken(api_key, api_secret).with_identity(identity).with_grants(grants).to_jwt()
```

Without that grant, `connect()` fails with `the role attribute was not set`.

## Robot host

Runs on the physical hardware. Your lerobot `Robot` talks to the motors and
cameras as before. `LiveKitTeleoperator` reads its features, builds the schema
from them and handles the network.

```python
from lerobot.robots.so_follower import SO101Follower, SO101FollowerConfig
from lerobot_teleoperator_livekit import (
    LiveKitTeleoperator,
    LiveKitTeleoperatorConfig,
)

robot = SO101Follower(SO101FollowerConfig(...))   # your existing physical robot
robot.connect()

teleop = LiveKitTeleoperator(
    LiveKitTeleoperatorConfig(
        url="wss://your-project.livekit.cloud",
        token=mint("robot", "session-1", API_KEY, API_SECRET),
        fps=30,
    ),
    robot=robot,                               # schema inferred from here
)
teleop.connect()

try:
    while running:
        obs = robot.get_observation()           # the physical robot stays in the loop
        teleop.send_feedback(obs)               # goes over the wire to the operator

        action = teleop.get_action()             # latest operator action, {} if none
        if action:
            robot.send_action(action)            # the physical robot executes

        sleep(1 / 30)
finally:
    teleop.disconnect()
    robot.disconnect()
```

`get_action()` returns `{}` when there is no action, or when the latest one is
older than the action group's `max_age_ms`.

### The inferred schema

- **State fields** are the scalar entries of `robot.observation_features`, and
  **action fields** the entries of `robot.action_features`. The Portal field
  names are the LeRobot keys as they are, for example `"shoulder_pan.pos"`.
  Every field is `f64`.
- **Cameras** are the tuple-valued entries of `robot.observation_features`,
  with their shape as `width` and `height` when both are even.
- There is one state group and one action group, both named `default`, and
  every group and camera runs at `fps`. Call `send_feedback` at least that
  often.
- With no `views:` there is one view, `default`, of the state group and every
  camera.

### Writing the schema by hand

For several groups at their own rates, views or `meta`, pass a schema
instead. RPCs are functions, declared under their keys as `@robot.rpc` takes
them:

```python
teleop = LiveKitTeleoperator(
    LiveKitTeleoperatorConfig(url=..., token=..., schema="portal.yaml"),
    robot=robot,
    rpc_handlers={"home": home},              # home is type-hinted, with a docstring
)
```

`schema` is a path or the yaml text. It replaces the inferred schema and every
option below it in the config. Its state and action field names must be the
local robot's feature keys and its camera names the robot's camera keys, or the
constructor raises `ValueError`.

### CLI mode

lerobot's `--teleop.type=livekit` path instantiates the plugin from config only and
cannot pass a `Robot` reference. Fill in `motors` and `camera_names`, or
`schema`:

```python
LiveKitTeleoperatorConfig(
    url=..., token=..., fps=30,
    motors=("shoulder", "elbow", "wrist"),     # fields shoulder.pos, elbow.pos, wrist.pos
    camera_names=("cam1",),
)
```

When `robot=` is passed to the constructor, those two fields are ignored.

## Operator host

Runs wherever you drive from. Nothing about the remote robot is configured
here: `connect()` finds the robot in the room and reads its schema, which
becomes `observation_features` and `action_features`.

```python
from lerobot.teleoperators.so_leader import SO101Leader, SO101LeaderConfig
from lerobot_robot_livekit import LiveKitRobot, LiveKitRobotConfig

leader = SO101Leader(SO101LeaderConfig(...))
leader.connect()

robot = LiveKitRobot(
    LiveKitRobotConfig(
        url="wss://your-project.livekit.cloud",
        token=mint("operator", "session-1", API_KEY, API_SECRET),
    ),
)
robot.connect()                                # waits for the robot, reads its schema

try:
    while running:
        obs = robot.get_observation()          # state and frames from remote, {} if none yet
        action = leader.get_action()           # local teleop produces the action
        robot.send_action(action)              # forwarded over LiveKit
        sleep(1 / 30)
finally:
    robot.disconnect()
    leader.disconnect()
```

- `robot.schema` is the remote robot's schema once connected.
- `get_observation()` reads one view, `config.view`. Left unset, it is the
  robot's first view.
- `send_action()` ignores keys the robot's schema does not declare.
- `connect()` raises `PortalError.NoRobot` if no robot shows up within
  `find_robot_timeout_s`.

### Features before `connect()`

Some lerobot tools, such as `lerobot-record`, read `observation_features` and
`action_features` before connecting. Declare them up front:

```python
LiveKitRobot(cfg, teleop=leader)               # motors from the leader's action_features

LiveKitRobotConfig(
    url=..., token=...,
    motors=("shoulder", "elbow", "wrist"),     # shoulder.pos, elbow.pos, wrist.pos
    camera_names=("cam1",),
    camera_height=480, camera_width=640,
)
```

State is assumed to mirror action. When it does not, give
`observation_features` instead, as a dict such as
`{"shoulder.pos": float, "cam1": (480, 640, 3)}`. Once connected, the robot's
schema replaces the declaration, and a warning names the keys that differ.

## Config reference

`LiveKitTeleoperatorConfig`, on the robot host:

| Field | Default | Purpose |
|---|---|---|
| `url` | `""` | LiveKit server URL. Required. |
| `token` | `""` | JWT with grants for this side's identity and room. Required. |
| `fps` | `30` | Rate of the state group, the action group and every camera of the inferred schema. |
| `schema` | `None` | A hand-written schema, as a path or yaml text. Replaces the inferred one and every field below. |
| `motors` | `()` | Motor names, without `.pos`, when no local `Robot` is passed. |
| `camera_names` | `()` | Camera names, when no local `Robot` is passed. |
| `video_codec` | `"h264"` | Codec of every camera: `h264`, `vp8`, `vp9`, `av1` or `h265`. |
| `video_max_bitrate_kbps` | `None` | Encoder cap. `None` is the default, 10 Mbps. |
| `video_simulcast` | `False` | Publish several quality layers. |
| `video_screencast` | `False` | Keep the resolution under pressure and drop frames instead. |
| `action_max_age_ms` | `None` | `get_action` stops returning an action older than this. `None` is two periods of `fps`. |
| `reuse_stale_frames` | `False` | Sets `stall_behavior: hold` on every camera, so observations keep a silent camera's last frame. |

`LiveKitRobotConfig`, on the operator host:

| Field | Default | Purpose |
|---|---|---|
| `url` | `""` | LiveKit server URL. Required. |
| `token` | `""` | JWT with grants for this side's identity and room. Required. |
| `auto_claim_control` | `True` | Become the active operator on connect so the robot accepts our actions. Turn it off in HITL setups where another participant arbitrates. |
| `view` | `None` | The view `get_observation` reads. `None` is the robot's first view. |
| `find_robot_timeout_s` | `30.0` | How long `connect()` waits for the robot. |
| `motors`, `camera_names`, `camera_height`, `camera_width`, `observation_features` | | Features to show before `connect()`. See [above](#features-before-connect). |
| `time_sync_source` | `PORTAL` | `PORTAL` syncs to the robot's clock. `SYSTEM` trusts this host's clock, for hosts already synced by PTP or GPS. See [Time sync](api.md#time-sync). |

## Notes

- **Frames** are `(H, W, 3)` uint8 RGB arrays on both hosts.
- **One plugin per process.** Each plugin runs its own asyncio loop in a
  daemon thread between `connect()` and `disconnect()`, and all Portal peers
  in a process must share one loop. Run the two sides in separate processes.
  To register Portal callbacks directly, reach into `plugin._portal` from code
  running on that loop.
- **Plugin discovery is import-time.** Import `lerobot_robot_livekit` or
  `lerobot_teleoperator_livekit` before instantiating the config, or have the
  package on the import path for `--robot.type=livekit`.
- **The robot-side schema is fixed at construction**, from the features then.

## Troubleshooting

More in [Troubleshooting](../06-troubleshooting.md).

| Symptom | Likely cause |
|---|---|
| `the schema was not stored` on the robot host | The LiveKit server does not have data blobs enabled. |
| `PortalError.NoRobot` from `LiveKitRobot.connect()` | The robot host is not in the room, or runs another Portal release. Check the room name in both tokens. |
| Observations always empty | No observation has been built yet. Check that the robot host calls `send_feedback` with every state key and every camera at `fps`. |
| Robot receives no actions, no errors | `active_operator` is unset or pointing elsewhere. The plugin claims control by default. With `auto_claim_control=False`, have another peer set it. Also check `action_max_age_ms` against the link's delay. |
| `ValueError: ... to derive its schema` | The robot-side constructor got no local `Robot`, no `motors` or `camera_names`, and no `schema`. |

## Reference

- [Schema](schema.md). What the robot side builds, and what you can write by hand.
- [API reference](api.md). What the plugins are built on.
- [Recording](../04-recording.md). `livekit-portal convert` turns recorded
  sessions into a LeRobot v3 dataset.
- [`examples/python/so101/`](../../examples/python/so101). A two-arm setup on real hardware.
