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

from _common import HERE, env_int, env_str, load_env, mint_token, pace, required_env

IDENTITY = "so101-robot"
SCHEMA = HERE / "portal.yaml"


def main() -> None:
    load_env()
    url = required_env("LIVEKIT_URL")
    room = required_env("LIVEKIT_ROOM")
    schema = RobotSchema.parse(SCHEMA)
    fps = int(schema.state["arm"].rate)

    robot = SO101Follower(SO101FollowerConfig(
        id=env_str("SO101_FOLLOWER_ID", "so101_follower"),
        port=required_env("SO101_FOLLOWER_PORT"),
        cameras={name: OpenCVCameraConfig(
            index_or_path=env_int("SO101_CAMERA_INDEX", 0),
            fps=int(video.rate),
            width=video.width,
            height=video.height,
        ) for name, video in schema.videos.items()},
    ))
    teleop = LiveKitTeleoperator(LiveKitTeleoperatorConfig(
        url=url,
        token=mint_token(IDENTITY, room),
        schema=str(SCHEMA),
    ), robot=robot)

    robot.connect()
    teleop.connect()
    print(f"[robot] '{IDENTITY}' in '{room}' @ {fps} fps; ctrl-c to stop")

    try:
        for _ in pace(fps):
            # get_action() is empty once the operator stops sending: the arm holds.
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
