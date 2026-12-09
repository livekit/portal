# Control handoffs

In this tutorial a policy drives the quickstart robot, a human takes over for
10 seconds, and control goes back to the policy. Both operators stay connected
and keep receiving observations the whole time. The robot's output shows whose
actions it accepts at each stage.

You don't need hardware. The human sends fixed joint targets so its actions are
easy to recognize.

## Before you start

Complete the [quickstart](01-quickstart.md) and keep `portal_token.py`,
`portal.yaml` and `robot.py` in one directory. Use the same Python environment
and LiveKit credentials in every terminal.

## 1. Write the policy

The policy claims control at startup, then answers every observation of the
`policy` view the schema declares. Save it as `policy.py`.

```python
# policy.py
import asyncio
import os

from livekit.portal import Operator

from portal_token import mint

IDENTITY = "policy-v1"


async def main() -> None:
    op = Operator()

    def on_observation(obs) -> None:
        # Your model goes here. This one mirrors the state back.
        op.send_action(dict(obs.state), in_reply_to_ts_us=obs.timestamp_us)

    op.on_observation(on_observation, view="policy")
    op.on_active_operator_changed(
        lambda who: print(f"[policy] {'in control' if who == IDENTITY else f'standing by, {who} drives'}")
    )

    await op.connect(os.environ["LIVEKIT_URL"], mint(IDENTITY))
    await op.find_robot_participant()
    await op.set_active_operator(IDENTITY)

    try:
        await asyncio.sleep(300)
    finally:
        await op.disconnect()


if __name__ == "__main__":
    asyncio.run(main())
```

The policy keeps sending while the human drives. The robot drops those actions,
and a recorder can still keep them.

## 2. Write the human operator

A real teleoperator reads a leader arm or a gamepad. This one waits for Enter,
takes control, holds every joint at zero for 10 seconds, and returns control to
the policy. Save it as `teleop.py`.

```python
# teleop.py
import asyncio
import os

from livekit.portal import Operator

from portal_token import mint

IDENTITY = "human"
POLICY = "policy-v1"
RATE = 30
ZERO = {"j1": 0.0, "j2": 0.0, "gripper": False}


async def main() -> None:
    op = Operator()
    await op.connect(os.environ["LIVEKIT_URL"], mint(IDENTITY))
    await op.find_robot_participant()
    # A view of this operator's own. Views are added after the robot is found.
    op.add_view("teleop", rate=RATE, include=["arm", "cam1"])

    try:
        await asyncio.to_thread(input, "Press Enter to take control for 10 seconds. ")
        await op.set_active_operator(IDENTITY)
        print("[human] in control")
        try:
            for _ in range(RATE * 10):
                obs = op.get_observation("teleop")
                if obs is not None:
                    op.send_action(ZERO, in_reply_to_ts_us=obs.timestamp_us)
                await asyncio.sleep(1 / RATE)
        finally:
            await op.set_active_operator(POLICY)
            print(f"[human] returned control to {POLICY}")
    finally:
        await op.disconnect()


if __name__ == "__main__":
    asyncio.run(main())
```

## 3. Run the handoff

Three terminals, same directory. Start the robot first. If your quickstart
`robot.py` stops after a minute, raise its loop count so it outlives the
handoff.

```bash
python robot.py       # terminal 1
python policy.py      # terminal 2, wait for "[robot] action from policy-v1"
python teleop.py      # terminal 3, then press Enter
```

The robot prints the sender of every action it accepts:

```text
[robot] action from policy-v1: {'j1': 0.84, ...}
[robot] action from human: {'j1': 0.0, 'j2': 0.0, 'gripper': False}
...
[robot] action from policy-v1: {'j1': -0.41, ...}
```

The policy prints `in control`, `standing by, human drives`, then `in control`
again. Neither operator disconnected or restarted. To repeat the handoff, run
`teleop.py` again while the other two are up.

## How it works

The robot accepts actions from one **active operator**, named by a participant
attribute on the robot. Any operator or observer moves it with
`set_active_operator(identity)`, which returns once the room has the change.

- **Claim control before sending actions.** A new robot has no active operator
  and drops every action until one is set.
- **Inactive operators get no error.** Their actions reach the robot and are
  dropped. Check `op.get_active_operator()` or `on_active_operator_changed`.
- **There is no built-in priority.** The last accepted request wins. Use a
  [supervisor](#coordinate-more-operators) when one process should decide.
- **Only Portal operators and observers may steer.** A participant with another
  role, or on another Portal version, gets RPC error `2003`.
- **Disconnecting does not clear control.** The active identity stays set, so
  the same operator resumes after a reconnect. Someone must move it elsewhere.
- **`None` drops actions from everyone.** It does not stop the hardware.
- **The deadman is `max_age_ms` on each action group.** The robot drops an
  action older than that on arrival, and `robot.get_action(group)` returns
  `None` once the group's newest action is that old. Treat `None` as stop. See
  [The action deadman](05-tuning.md#the-action-deadman).

An action carries `sender` and `active`. They say who sent it and whether that
sender was in control at the receiver. They do not confirm the hardware moved.

## Coordinate more operators

Direct handoffs work when one policy and one human trust each other. With more
operators, or rules about who may take over and when, make one **supervisor**
the only peer that calls `set_active_operator`. Operators ask with a keypoint.

```python
# supervisor.py
import asyncio
import os

from livekit.portal import Observer, PortalError, Role, RpcError

from portal_token import mint

POLICY = "policy-v1"


async def main() -> None:
    obs = Observer()
    requests: asyncio.Queue = asyncio.Queue()

    def on_keypoint(kp) -> None:
        if kp.type == "takeover":
            requests.put_nowait(kp.sender)
        elif kp.type == "release" and kp.sender == obs.get_active_operator():
            requests.put_nowait(POLICY)

    def on_participants_changed(participants) -> None:
        active = obs.get_active_operator()
        if active is not None and active not in [p.identity for p in participants]:
            requests.put_nowait(POLICY if active != POLICY else None)

    obs.on_keypoint(on_keypoint)
    obs.on_participants_changed(on_participants_changed)

    await obs.connect(os.environ["LIVEKIT_URL"], mint("supervisor"))
    await obs.find_robot_participant()
    await obs.set_active_operator(POLICY)

    try:
        while True:
            driver = await requests.get()
            operators = [p.identity for p in obs.get_participants() if p.role == Role.OPERATOR]
            if driver is not None and driver not in operators:
                continue
            try:
                await obs.set_active_operator(driver)
            except (PortalError, RpcError) as e:   # NoRobot while the robot is away
                print(f"[supervisor] {driver}: {e}")
    finally:
        await obs.disconnect()


if __name__ == "__main__":
    asyncio.run(main())
```

In `policy.py`, drop the `set_active_operator` call. In `teleop.py`, replace the
two calls with `await op.send_keypoint("takeover")` and
`await op.send_keypoint("release")`. Start the supervisor after the robot.

- **The supervisor decides, the robot enforces.** Nothing stops an operator
  from calling `set_active_operator` itself. If that matters, issue operator
  tokens from a server you control.
- **A crash is noticed late.** A clean `disconnect()` fires `on_participants_changed`
  at once. A peer that crashes is only noticed when the LiveKit server times it
  out, about 20 seconds later. Until then the robot executes nothing, so the
  deadman above matters here too.

## Next steps

- [Recording](04-recording.md). Save the policy attempt and the human
  correction, and turn them into a dataset.
- [API reference](reference/api.md). Control methods, callbacks and action
  subscription.
