"""The benchmark teleoperator: replies to every observation at once, and
measures how long each stream took to arrive.

  video   capture to decoded frame
  state   capture to state, per group
  obs     capture to observation
"""
import asyncio

from livekit.portal import Observation, Operator, State, VideoFrameData
from _common import Settings, Stats, fmt_us


async def main() -> None:
    settings = Settings.from_env()
    op = Operator()

    await op.connect(settings.url, settings.token("teleoperator"))
    schema = (await op.find_robot_participant()).get_schema()
    view = op.get_views()[0]
    action = dict.fromkeys(schema.action_fields(), 0.0)

    stats = Stats(
        "teleoperator",
        obs=view.rate,
        video=schema.videos["cam1"].rate,
        **{name: group.rate for name, group in schema.state.items()},
    )

    # After the clock syncs, get_time_us() is on the robot's clock, so
    # `now - timestamp_us` is a one-way latency even across machines.
    def on_video_frame(_track: str, frame: VideoFrameData) -> None:
        now = op.get_time_us()
        stats["video"].record(now - frame.timestamp_us, now)

    def on_state(state: State) -> None:
        now = op.get_time_us()
        stats[state.group].record(now - state.timestamp_us, now)

    def on_observation(obs: Observation) -> None:
        now = op.get_time_us()
        stats["obs"].record(now - obs.timestamp_us, now)
        # A zero-latency policy: answer straight away.
        op.send_action(action, in_reply_to_ts_us=obs.timestamp_us)

    op.on_video_frame("cam1", on_video_frame)
    op.on_state(on_state)
    op.on_observation(on_observation, view=view.name)

    await op.set_active_operator(op.identity)

    await asyncio.sleep(settings.warmup)
    stats.reset()
    # Portal's metrics count from construction: counters are taken from here.
    start = op.get_metrics()

    m = start
    while op.get_robot_participant() is not None:
        m = op.get_metrics()
        stats.print_live()
        await asyncio.sleep(1)

    stats.print_report()
    print(
        f"  portal   rtt_p95={fmt_us(m.rtt.rtt_us_p95)}"
        f" clock_uncertainty={fmt_us(m.time_sync.uncertainty_us)}"
        f" sample_age_p95={fmt_us(m.sync.sample_age_us_p95)}"
        f" observations_dropped={m.sync.observations_dropped - start.sync.observations_dropped}"
        f" states_received={m.transport.states_received - start.transport.states_received}"
        f" actions_sent={m.transport.actions_sent - start.transport.actions_sent}"
    )
    await op.disconnect()


if __name__ == "__main__":
    asyncio.run(main())
