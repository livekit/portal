# End-to-end encryption

Pass the same key to every peer's constructor and only peers holding it can
read the session. Portal hands the key to the LiveKit SDK, which encrypts each
video frame, data track frame and data packet with AES-GCM before sending. The
server routes what it cannot read.

## Setup

Pass `e2ee_key` to the constructor.

```python
import os

from livekit.portal import Robot

robot = Robot("portal.yaml", e2ee_key=os.environ["PORTAL_E2EE_KEY"].encode())
await robot.connect(url, token)
```

`Operator` and `Observer` take the same argument:

```python
from livekit.portal import Operator

op = Operator(e2ee_key=os.environ["PORTAL_E2EE_KEY"].encode())
```

The key is not part of the [schema](schema.md), which every peer in the room
can read. Use 32 random bytes (`os.urandom(32)`) and load them from an
environment variable or a secret manager.

## Coverage

| Traffic | Encrypted |
|---|---|
| WebRTC video (H264, VP8, VP9, AV1, H265) | Yes |
| State, action and telemetry data tracks | Yes |
| Keypoints and time sync packets | Yes |
| RPC calls and replies | Yes |
| The robot's schema (the yaml, with its `meta`) | No |
| Participant identities and room metadata | No |
| Track names and signaling | No |
| Token exchange with the LiveKit server | No, TLS only |

Two things are not covered:

- **The schema.** It is stored on the server as a data blob, and a peer without
  the key can still fetch it. Keep secrets out of the yaml and its `meta`.
- **The active operator.** It is a participant attribute, so the server and
  everyone in the room can read which operator holds control.

## Mismatched or missing key

A peer with no key, or a different one, fails quietly: there is no handshake
error.

- `find_robot_participant()` raises `PortalError.TimeSyncTimeout` or
  `PortalError.NoRobot`, whichever timer fires first, because the clock
  packets cannot be read.
- State, actions and observations never arrive. Video is black, green or
  corrupt.

Confirm both sides load byte-identical keys. A trailing newline from a file
read or a shell variable is the usual cause.

```python
key = os.environ["PORTAL_E2EE_KEY"].encode()
print(len(key))   # 32, on both sides
```

## Reference

- [API reference](api.md#construct-and-connect). The constructor arguments.
- [Wire protocol](wire-protocol.md#end-to-end-encryption). What a peer in
  another SDK has to do.
