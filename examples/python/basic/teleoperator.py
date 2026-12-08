"""The teleoperator: finds the robot, takes control, watches its camera and
state, and sends actions back."""
import asyncio

from livekit.portal import Operator
from _common import Settings, print_metrics, ticks


async def main() -> None:
    settings = Settings.from_env()
    op = Operator()

    await op.connect(settings.url, settings.token("teleoperator"))
    # No yaml here: the robot's schema comes from the room.
    robot = await op.find_robot_participant()
    schema = robot.get_schema()
    view = schema.views["teleop"]
    print(f"[teleoperator] found {robot.identity}: views {list(schema.views)}, rpcs {list(schema.rpcs)}")

    # The robot ignores everyone until someone takes control.
    await op.set_active_operator(op.local_identity())
    await op.perform_rpc("say", payload="hello")

    rate = int(view.rate)
    async for i in ticks(rate, settings.duration):
        obs = op.get_observation(view.name)
        if obs is None:
            continue

        # Your teleop device or policy goes here. This one mirrors the state back.
        action = {name: obs.state[name] for name in schema.action_fields()}
        op.send_action(action, in_reply_to_ts_us=obs.timestamp_us)

        if i % rate == 0:
            frame = obs.frames["cam1"]
            print(f"[teleoperator] {frame.width}x{frame.height} frame, state {obs.state}")
            print_metrics("teleoperator", op.metrics())

    await op.disconnect()


if __name__ == "__main__":
    asyncio.run(main())
