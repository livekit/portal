"""The benchmark robot: streams video and state, and measures what comes back.

  loop    capture to the action that answers it. This bounds your control loop.
  action  the operator's send_action to the robot's on_action
  send    how long send_video_frame blocks the robot
"""
import asyncio
import time

from livekit.portal import Action, Robot
from _common import Settings, Stats, fmt_us, test_frames, ticks


async def main() -> None:
    settings = Settings.from_env()
    robot = Robot(settings.schema())
    schema = robot.get_schema()
    state_fields = list(schema.state_fields())

    # One reply per observation, and observations come at the first group's rate.
    reply_rate = settings.state_rates[0]
    stats = Stats("robot", loop=reply_rate, action=reply_rate, send=None)

    def on_action(action: Action) -> None:
        # The teleoperator is synced to this clock, so these are true latencies.
        now = robot.get_time_us()
        stats["action"].record(now - action.timestamp_us, now)
        stats["loop"].record(now - action.in_reply_to_ts_us, now)

    robot.on_action(on_action)

    await robot.connect(settings.url, settings.token("robot"))
    while robot.get_active_operator() is None:
        await asyncio.sleep(0.1)

    # Tick at the fastest rate. Portal thins each group and the camera to its own.
    rate = max(settings.fps, *settings.state_rates)
    frames = test_frames(settings.width, settings.height, 30)
    start = robot.get_metrics()
    async for i in ticks(rate, settings.warmup + settings.duration):
        if i == int(settings.warmup * rate):
            stats.reset()
            start = robot.get_metrics()

        ts = robot.get_time_us()
        started = time.perf_counter()
        robot.send_video_frame("cam1", frames[i % len(frames)], timestamp_us=ts)
        stats["send"].record(int((time.perf_counter() - started) * 1e6), ts)
        robot.send_state(dict.fromkeys(state_fields, i / rate), timestamp_us=ts)

        if i % int(rate) == 0:
            stats.print_live()

    # Let the last replies land.
    await asyncio.sleep(1)
    stats.print_report()
    # Portal's metrics count from construction: counters are taken from the end of warmup.
    m = robot.get_metrics()
    print(
        f"  portal   e2e_p50={fmt_us(m.policy.e2e_us_p50)} e2e_p95={fmt_us(m.policy.e2e_us_p95)}"
        f" states_sent={m.transport.states_sent - start.transport.states_sent}"
        f" actions_received={m.transport.actions_received - start.transport.actions_received}"
    )
    await robot.disconnect()


if __name__ == "__main__":
    asyncio.run(main())
