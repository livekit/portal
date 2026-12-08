"""Run on the operator's side: a local SO-101 leader drives the remote
follower, shown in a Rerun viewer.

    cp .env.example .env  # fill in API_KEY / API_SECRET / serial port
    uv run teleoperator.py
"""
from lerobot.teleoperators.so_leader import SO101Leader, SO101LeaderConfig
from lerobot_robot_livekit import LiveKitRobot, LiveKitRobotConfig

from _common import env_str, load_env, log_metrics, log_step, mint_token, pace, required_env, start_viewer

IDENTITY = "so101-operator"
VIEW = "teleop"


def main() -> None:
    load_env()
    url = required_env("LIVEKIT_URL")
    room = required_env("LIVEKIT_ROOM")

    leader = SO101Leader(SO101LeaderConfig(
        id=env_str("SO101_LEADER_ID", "so101_leader"),
        port=required_env("SO101_LEADER_PORT"),
    ))
    # Nothing about the follower is configured here: connect() reads its schema.
    robot = LiveKitRobot(LiveKitRobotConfig(url=url, token=mint_token(IDENTITY, room), view=VIEW))

    leader.connect()
    robot.connect()
    fps = int(robot.schema.views[VIEW].rate)
    start_viewer(room, next(iter(robot.schema.videos)))
    print(f"[operator] '{IDENTITY}' in '{room}' @ {fps} fps; ctrl-c to stop")

    try:
        for i in pace(fps):
            if action := leader.get_action():
                robot.send_action(action)
            observation = robot.get_observation()

            log_step(robot, observation, action)
            if i % fps == 0:
                print(f"[operator] {log_metrics(robot.get_metrics())}")
    except KeyboardInterrupt:
        print("\n[operator] stopping ...")
    finally:
        robot.disconnect()
        leader.disconnect()


if __name__ == "__main__":
    main()
