"""Everything in the SO-101 example that is not Portal: env, tokens, pacing,
and the Rerun viewer on the operator side."""
from __future__ import annotations

import datetime
import os
import pathlib
import time
from dataclasses import dataclass
from typing import Iterator

import numpy as np
import rerun as rr
import rerun.blueprint as rrb
from dotenv import load_dotenv
from lerobot.utils.visualization_utils import init_rerun
from livekit import api

HERE = pathlib.Path(__file__).parent


@dataclass(frozen=True)
class Settings:
    url: str
    room: str
    # Robot side.
    follower_port: str
    follower_id: str
    camera_index: int
    # Operator side.
    leader_port: str
    leader_id: str

    @classmethod
    def from_env(cls) -> Settings:
        load_dotenv(HERE / ".env")
        load_dotenv(HERE / ".env.local", override=True)
        env = os.environ.get
        return cls(
            url=os.environ["LIVEKIT_URL"],
            room=os.environ["LIVEKIT_ROOM"],
            follower_port=env("SO101_FOLLOWER_PORT", ""),
            follower_id=env("SO101_FOLLOWER_ID", "so101_follower"),
            camera_index=int(env("SO101_CAMERA_INDEX", 0)),
            leader_port=env("SO101_LEADER_PORT", ""),
            leader_id=env("SO101_LEADER_ID", "so101_leader"),
        )

    def token(self, identity: str) -> str:
        grants = api.VideoGrants(
            room_join=True,
            room=self.room,
            can_publish=True,
            can_subscribe=True,
            can_update_own_metadata=True,
        )
        # Zero playout delay: don't let the receiver buffer video for smoothness.
        room_config = api.RoomConfiguration(name=self.room, min_playout_delay=0, max_playout_delay=1)
        return (
            api.AccessToken(os.environ["LIVEKIT_API_KEY"], os.environ["LIVEKIT_API_SECRET"])
            .with_identity(identity)
            .with_grants(grants)
            .with_room_config(room_config)
            .with_ttl(datetime.timedelta(hours=6))
            .to_jwt()
        )


def pace(fps: int) -> Iterator[int]:
    """Yield tick indices at `fps`, sleeping between ticks. Resets on overrun."""
    interval = 1.0 / fps
    next_tick = time.monotonic()
    i = 0
    while True:
        yield i
        i += 1
        next_tick += interval
        sleep_for = next_tick - time.monotonic()
        if sleep_for > 0:
            time.sleep(sleep_for)
        else:
            next_tick = time.monotonic()


def start_viewer(room: str, camera_name: str) -> None:
    init_rerun(session_name=f"so101-{room}")
    rr.send_blueprint(rrb.Blueprint(
        rrb.Horizontal(
            rrb.Spatial2DView(origin=f"/observation/{camera_name}", name="Camera"),
            rrb.Vertical(
                rrb.TimeSeriesView(origin="/observation", name="Observation (state)"),
                rrb.TimeSeriesView(origin="/action", name="Action (commanded)"),
                rrb.TimeSeriesView(origin="/metrics", name="Portal metrics"),
            ),
            column_shares=[2, 3],
        ),
        collapse_panels=True,
    ))


def log_step(robot, observation: dict | None, action: dict | None) -> None:
    if ts_us := robot.last_observation_timestamp_us:
        rr.set_time("robot_time", timestamp=ts_us / 1e6)
        rr.log("metrics/obs_age_ms", rr.Scalars((robot.get_time_us() - ts_us) / 1e3))
    for namespace, data in (("observation", observation or {}), ("action", action or {})):
        for k, v in data.items():
            if isinstance(v, np.ndarray):
                rr.log(f"{namespace}/{k}", rr.Image(v).compress())
            else:
                rr.log(f"{namespace}/{k}", rr.Scalars(float(v)))


def log_metrics(m) -> str:
    values_us = {
        "rtt_p95": m.rtt.rtt_us_p95,
        "sample_age_p95": m.sync.sample_age_us_p95,
        "state_jitter": m.transport.state_jitter_us,
        "action_jitter": m.transport.action_jitter_us,
    }
    parts = []
    for name, us in values_us.items():
        if us is not None:
            rr.log(f"metrics/{name}_ms", rr.Scalars(us / 1e3))
            parts.append(f"{name}={us / 1e3:.1f}ms")
    rr.log("metrics/observations_dropped", rr.Scalars(float(m.sync.observations_dropped)))
    parts.append(f"observations_dropped={m.sync.observations_dropped}")
    return " ".join(parts)
