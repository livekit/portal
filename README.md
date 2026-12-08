<picture>
  <source media="(prefers-color-scheme: dark)" srcset="/.github/banner_dark.png">
  <source media="(prefers-color-scheme: light)" srcset="/.github/banner_light.png">
  <img style="width:100%;" alt="The LiveKit icon, the name of the repository and some sample code in the background." src="https://raw.githubusercontent.com/livekit/portal/main/.github/banner_light.png">
</picture>

<h1 align="center">LiveKit Portal</h1>

<p align="center">
  <a href="https://github.com/livekit/portal/actions/workflows/tests.yml"><img src="https://github.com/livekit/portal/actions/workflows/tests.yml/badge.svg?branch=main" alt="tests"></a>
  <a href="https://pypi.org/project/livekit-portal/"><img src="https://img.shields.io/pypi/v/livekit-portal" alt="PyPI"></a>
  <a href="LICENSE"><img src="https://img.shields.io/badge/License-Apache_2.0-blue.svg" alt="License"></a>
  <a href="https://www.python.org/downloads/"><img src="https://img.shields.io/badge/python-3.10%2B-blue" alt="Python 3.10+"></a>
</p>

<!--BEGIN_DESCRIPTION-->
<p align="center"><b>Teleoperate robots, run remote policies, and record HITL demonstrations with LiveKit Portal.</b></p>
<!--END_DESCRIPTION-->

<p align="center">
  <a href="docs/01-quickstart.md">Quickstart</a> ·
  <a href="docs/">Documentation</a> ·
  <a href="#examples">Examples</a> ·
  <a href="#benchmark">Benchmark</a>
</p>

LiveKit Portal carries camera frames and robot state from a robot to its
operators, and control actions back, over a LiveKit room. It works with any
robotics stack, on LiveKit Cloud or a self-hosted server, and ships an optional
[LeRobot](docs/reference/lerobot.md) integration.

## When to use it

Your robot has two operators: a policy in the cloud and a human ready to take
over. The policy misses a grasp. The human takes control, demonstrates a
correction and hands control back. You want the whole session recorded to
improve the policy. WebRTC, WebSockets or MoQ give you transport. Three
problems are still yours.

**Coordinating control.** You have to track participants, pick the active
operator, and reject everyone else's commands through handoffs and reconnects.

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/images/why-arbitration-dark.svg">
  <img alt="A policy and a human send actions over WebRTC, WebSockets or MoQ; session state and the gate that picks the active operator are yours to build." src="docs/images/why-arbitration-light.svg" width="100%">
</picture>

**Keeping observations aligned.** A frame and a joint reading captured together
arrive at different times, and a slow stream must not hold up the loop.

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/images/why-timing-dark.svg">
  <img alt="A frame and a joint reading captured together arrive 12 ms and 85 ms later, so stamping on arrival puts them 73 ms apart." src="docs/images/why-timing-light.svg" width="100%">
</picture>

**Recording the whole session.** A recorder on the human's machine misses the
policy's attempt, and per-machine logs disagree on when control changed.

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/images/why-recording-dark.svg">
  <img alt="A teleop-only recorder loses the policy's attempt, and per-machine logs disagree on when the handoff happened." src="docs/images/why-recording-light.svg" width="100%">
</picture>

Portal puts the robot, both operators and an independent recorder in one room.

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/images/portal-room-dark.svg">
  <img alt="The robot, a policy, a human and a recorder in one LiveKit room, sharing video and data tracks, the active_operator attribute and the robot's clock." src="docs/images/portal-room-light.svg" width="100%">
</picture>

- **One active operator.** The robot runs one operator's actions, and one call
  moves control. [Control handoffs](docs/03-control-handoffs.md).
- **One clock.** Everyone syncs to the robot's clock. State groups and cameras
  publish at their own rates, and a view gives a consumer the newest sample of
  each at one capture timestamp. [Concepts](docs/02-concepts.md).
- **One recording.** An observer records frames, state, both operators'
  actions and episode marks on that timeline. [Recording](docs/04-recording.md).
- **A robot that describes itself.** The robot stores its schema in the room.
  Operators fetch it, and its declared RPCs become tools for LiveKit agents.
  [Schema](docs/reference/schema.md).

## Get started

```bash
pip install livekit-portal    # or: uv add livekit-portal
```

```python
from livekit.portal import Operator, Robot

robot = Robot("portal.yaml")                 # the robot's schema
await robot.connect(url, robot_token)
robot.send_state({"j1": 0.1, "j2": -0.3})

op = Operator()                              # fetches the schema from the room
await op.connect(url, operator_token)
await op.find_robot_participant()
await op.set_active_operator(op.local_identity())
op.on_observation(lambda obs: op.send_action(policy(obs), in_reply_to_ts_us=obs.timestamp_us))
```

The [quickstart](docs/01-quickstart.md) builds this loop step by step, with no
hardware. Then read [Concepts](docs/02-concepts.md), or go to the
[documentation index](docs/) and the [API reference](docs/reference/api.md).

- A self-hosted `livekit-server` needs `enable_participant_data_blob: true`.
- Upgrading from v0.3? See [Migrating to v0.4](docs/07-migrating-to-v0.4.md).
- The [browser package](js/README.md) is not ported to v0.4 yet.

## Examples

- [Basic](examples/python/basic). Robot, teleoperator and observer with
  synthetic video: control handoff, RPC and recording. No hardware.
- [SO-101](examples/python/so101). A remote leader arm driving a physical
  follower through the LeRobot plugins.
- [Benchmark](examples/python/benchmark). Latency and jitter per stream and for
  the full loop, on your network.

## Benchmark

Capture-to-action round trip: from capture on the robot until the operator's
immediate reply reaches it. H264 at 640×480 and 30 fps, measured with v0.3.

| Setup | Loop RTT (p50) |
|---|---|
| Robot, operator and LiveKit server on one machine | 6.84 ms |
| Two machines in San Francisco, through LiveKit Cloud | 26.0 ms |
| San Francisco to Hanoi, through LiveKit Cloud | 264.5 ms |

Portal added under 2 ms over plain LiveKit within San Francisco, and stayed
within 3 ms of it to Hanoi. See the
[benchmark example](examples/python/benchmark/README.md) for the method and
full results, or run it on your own setup.

## License

Apache-2.0. See [LICENSE](LICENSE) for details.

<!--BEGIN_REPO_NAV-->
<br/><table>

<thead><tr><th colspan="2">LiveKit Ecosystem</th></tr></thead>
<tbody>
<tr><td>Agents SDKs</td><td><a href="https://github.com/livekit/agents">Python</a> · <a href="https://github.com/livekit/agents-js">Node.js</a></td></tr><tr></tr>
<tr><td>LiveKit SDKs</td><td><a href="https://github.com/livekit/client-sdk-js">Browser</a> · <a href="https://github.com/livekit/client-sdk-swift">Swift</a> · <a href="https://github.com/livekit/client-sdk-android">Android</a> · <a href="https://github.com/livekit/client-sdk-flutter">Flutter</a> · <a href="https://github.com/livekit/client-sdk-react-native">React Native</a> · <a href="https://github.com/livekit/rust-sdks">Rust</a> · <a href="https://github.com/livekit/node-sdks">Node.js</a> · <a href="https://github.com/livekit/python-sdks">Python</a> · <a href="https://github.com/livekit/client-sdk-unity">Unity</a> · <a href="https://github.com/livekit/client-sdk-unity-web">Unity (WebGL)</a> · <a href="https://github.com/livekit/client-sdk-esp32">ESP32</a> · <a href="https://github.com/livekit/client-sdk-cpp">C++</a></td></tr><tr></tr>
<tr><td>Starter Apps</td><td><a href="https://github.com/livekit-examples/agent-starter-python">Python Agent</a> · <a href="https://github.com/livekit-examples/agent-starter-node">TypeScript Agent</a> · <a href="https://github.com/livekit-examples/agent-starter-react">React App</a> · <a href="https://github.com/livekit-examples/agent-starter-swift">SwiftUI App</a> · <a href="https://github.com/livekit-examples/agent-starter-android">Android App</a> · <a href="https://github.com/livekit-examples/agent-starter-flutter">Flutter App</a> · <a href="https://github.com/livekit-examples/agent-starter-react-native">React Native App</a> · <a href="https://github.com/livekit-examples/agent-starter-embed">Web Embed</a></td></tr><tr></tr>
<tr><td>UI Components</td><td><a href="https://github.com/livekit/components-js">React</a> · <a href="https://github.com/livekit/components-android">Android Compose</a> · <a href="https://github.com/livekit/components-swift">SwiftUI</a> · <a href="https://github.com/livekit/components-flutter">Flutter</a></td></tr><tr></tr>
<tr><td>Server APIs</td><td><a href="https://github.com/livekit/node-sdks">Node.js</a> · <a href="https://github.com/livekit/server-sdk-go">Golang</a> · <a href="https://github.com/livekit/server-sdk-ruby">Ruby</a> · <a href="https://github.com/livekit/server-sdk-kotlin">Java/Kotlin</a> · <a href="https://github.com/livekit/python-sdks">Python</a> · <a href="https://github.com/livekit/rust-sdks">Rust</a> · <a href="https://github.com/agence104/livekit-server-sdk-php">PHP (community)</a> · <a href="https://github.com/pabloFuente/livekit-server-sdk-dotnet">.NET (community)</a></td></tr><tr></tr>
<tr><td>Resources</td><td><a href="https://docs.livekit.io">Docs</a> · <a href="https://docs.livekit.io/mcp">Docs MCP Server</a> · <a href="https://github.com/livekit/livekit-cli">CLI</a> · <a href="https://cloud.livekit.io">LiveKit Cloud</a></td></tr><tr></tr>
<tr><td>LiveKit Server OSS</td><td><a href="https://github.com/livekit/livekit">LiveKit server</a> · <a href="https://github.com/livekit/egress">Egress</a> · <a href="https://github.com/livekit/ingress">Ingress</a> · <a href="https://github.com/livekit/sip">SIP</a></td></tr><tr></tr>
<tr><td>Community</td><td><a href="https://community.livekit.io">Developer Community</a> · <a href="https://livekit.io/join-slack">Slack</a> · <a href="https://x.com/livekit">X</a> · <a href="https://www.youtube.com/@livekit_io">YouTube</a></td></tr>
</tbody>
</table>
<!--END_REPO_NAV-->
