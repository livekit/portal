"""Run on the **physical SO-101** side.

Drives a local SO-101 follower with one OpenCV camera, and exposes it over
a LiveKit Portal `Robot` session with the schema in `portal.yaml`. Pulls
actions from the remote operator each tick and forwards them to the arm;
pushes the arm's observation (joint positions + camera frame) back upstream.

Usage:
    cp .env.example .env  # fill in API_KEY / API_SECRET / serial port
    uv run robot.py
"""
from __future__ import annotations

from lerobot.cameras.opencv import OpenCVCameraConfig
from lerobot.robots.so_follower import SO101Follower, SO101FollowerConfig
from lerobot_teleoperator_livekit import (
    LiveKitTeleoperator,
    LiveKitTeleoperatorConfig,
)
from livekit.portal import RobotSchema

from _common import HERE, Settings, pace

IDENTITY = "so101-robot"
SCHEMA = HERE / "portal.yaml"


def main() -> None:
    settings = Settings.from_env()
    schema = RobotSchema.parse(SCHEMA)
    fps = int(schema.state["arm"].rate)

    robot = SO101Follower(SO101FollowerConfig(
        id=settings.follower_id,
        port=settings.follower_port,
        cameras={name: OpenCVCameraConfig(
            index_or_path=settings.camera_index,
            fps=int(video.rate),
            width=video.width,
            height=video.height,
        ) for name, video in schema.videos.items()},
    ))
    teleop = LiveKitTeleoperator(LiveKitTeleoperatorConfig(
        url=settings.url,
        token=settings.token(IDENTITY),
        schema=str(SCHEMA),
    ), robot=robot)

    robot.connect()
    teleop.connect()
    print(f"[robot] '{IDENTITY}' in '{settings.room}' @ {fps} fps; ctrl-c to stop")

    try:
        for _ in pace(fps):
            # teleop.get_action() is empty once the operator stops sending: the arm holds.
            teleop.send_feedback(robot.get_observation())
            if action := teleop.get_action():
                robot.send_action(action)
    except KeyboardInterrupt:
        print("\n[robot] stopping ...")
    finally:
        teleop.disconnect()
        robot.disconnect()


if __name__ == "__main__":
    main()
