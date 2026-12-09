"""The robot: owns the schema, streams a camera and its state, and executes
actions from the operator in control."""
import asyncio

from livekit.portal import Robot, RpcInvocationData
from _common import HERE, Settings, arm_state, camera_frame, print_metrics, ticks


async def main() -> None:
    settings = Settings.from_env()
    robot = Robot(HERE / "portal.yaml")
    cam = robot.get_schema().videos["cam1"]

    robot.on_active_operator_changed(lambda who: print(f"[robot] in control: {who}"))

    # Declared before connecting; Portal adds it to the schema the others fetch.
    @robot.rpc
    def say(text: str, call: RpcInvocationData) -> str:
        """Print a message on the robot."""
        print(f"[robot] {call.caller_identity} says: {text}")
        return "ok"

    await robot.connect(settings.url, settings.token("robot"))

    rate = int(cam.rate)
    async for i in ticks(rate, settings.duration):
        # One call per tick with every field. Portal sends each group at its own rate.
        ts = robot.get_time_us()
        robot.send_video_frame("cam1", camera_frame(i / rate, cam.width, cam.height), timestamp_us=ts)
        robot.send_state(arm_state(i / rate), timestamp_us=ts)

        # Latest action per group from the operator in control. Hand it to your
        # motors. A group goes missing once it is older than its max_age: stop.
        action = robot.get_action().get("arm")
        if action and i % rate == 0:
            print(f"[robot] action from {action.sender}: {action.values}")
            print_metrics("robot", robot.get_metrics())

    await robot.disconnect()


if __name__ == "__main__":
    asyncio.run(main())
