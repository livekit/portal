"""Everything in the benchmark that is not Portal: settings, tokens, synthetic
frames, pacing, and latency statistics."""
from __future__ import annotations

import asyncio
import datetime
import os
import pathlib
import time
from dataclasses import dataclass

import numpy as np
from dotenv import load_dotenv
from livekit import api

HERE = pathlib.Path(__file__).parent
JOINTS = 6


@dataclass(frozen=True)
class Settings:
    url: str
    room: str
    warmup: float
    duration: float
    # Robot only. The teleoperator reads these from the robot's schema.
    fps: float
    state_rates: list[float]
    codec: str
    width: int
    height: int

    @classmethod
    def from_env(cls) -> Settings:
        load_dotenv(HERE / ".env")
        env = os.environ.get
        return cls(
            url=os.environ["LIVEKIT_URL"],
            room=os.environ["LIVEKIT_ROOM"],
            warmup=float(env("PORTAL_WARMUP_SECONDS", 3)),
            duration=float(env("PORTAL_DURATION_SECONDS", 30)),
            fps=float(env("PORTAL_FPS", 30)),
            state_rates=[float(r) for r in env("PORTAL_STATE_RATES", env("PORTAL_FPS", "30")).split(",")],
            codec=env("PORTAL_CODEC", "h264"),
            width=int(env("PORTAL_FRAME_WIDTH", 640)),
            height=int(env("PORTAL_FRAME_HEIGHT", 480)),
        )

    def schema(self) -> dict:
        """With no `views` there is one view of everything, at the rate of the
        first state group."""

        def joints(prefix: str) -> list[dict]:
            return [{"name": f"{prefix}.j{i}", "dtype": "f32"} for i in range(JOINTS)]

        groups = [f"state{i or ''}" for i in range(len(self.state_rates))]
        return {
            "version": 2,
            "role": "robot",
            "state": [
                {"group": group, "rate": rate, "fields": joints(group)}
                for group, rate in zip(groups, self.state_rates)
            ],
            "action": [{"group": "arm", "rate": self.state_rates[0], "fields": joints("arm")}],
            "videos": [
                {"name": "cam1", "codec": self.codec, "rate": self.fps, "width": self.width, "height": self.height}
            ],
        }

    def token(self, identity: str) -> str:
        grants = api.VideoGrants(
            room_join=True,
            room=self.room,
            can_publish=True,
            can_subscribe=True,
            can_update_own_metadata=True,
        )
        # Zero playout delay: buffering video for smoothness would read as latency.
        room_config = api.RoomConfiguration(name=self.room, min_playout_delay=0, max_playout_delay=1)
        return (
            api.AccessToken(os.environ["LIVEKIT_API_KEY"], os.environ["LIVEKIT_API_SECRET"])
            .with_identity(identity)
            .with_grants(grants)
            .with_room_config(room_config)
            .with_ttl(datetime.timedelta(hours=1))
            .to_jwt()
        )


async def ticks(rate: float, duration: float):
    next_tick = time.monotonic()
    for i in range(int(duration * rate)):
        yield i
        next_tick += 1 / rate
        await asyncio.sleep(max(0.0, next_tick - time.monotonic()))


def test_frames(width: int, height: int, count: int) -> list[np.ndarray]:
    """Moving gradients plus noise, so the encoder works on every frame.
    Made up front so generating them stays out of the measurement."""
    rng = np.random.default_rng(0)
    x = np.arange(width, dtype=np.int32)
    y = np.arange(height, dtype=np.int32)[:, None]
    frames = []
    for i in range(count):
        r = np.broadcast_to((x + i * 8) % 256, (height, width))
        g = np.broadcast_to((y + i * 8) % 256, (height, width))
        b = (x + y + i * 8) % 256
        frame = np.stack([r, g, b], axis=-1).astype(np.uint8)
        frame ^= rng.integers(0, 8, size=frame.shape, dtype=np.uint8)
        frames.append(frame)
    return frames


def fmt_us(value: float | None) -> str:
    if value is None:
        return "-"
    return f"{value:.0f}us" if abs(value) < 1000 else f"{value / 1000:.2f}ms"


class Stream:
    """Latency samples for one stream, in microseconds. `rate` is the rate
    the stream is sent at, in Hz, when there is one."""

    def __init__(self, rate: float | None = None) -> None:
        self.rate = rate
        self.latency_us: list[int] = []
        self.arrived_us: list[int] = []

    def record(self, latency_us: int, arrived_us: int) -> None:
        self.latency_us.append(latency_us)
        self.arrived_us.append(arrived_us)

    def pct(self, p: float) -> float | None:
        return float(np.percentile(self.latency_us, p)) if self.latency_us else None


class Stats:
    """A named set of streams, with live and final printing. Each stream is
    given as `name=rate`, the rate it is sent at in Hz, or `None`."""

    def __init__(self, role: str, **rates: float | None) -> None:
        self.role = role
        self.streams = {name: Stream(rate) for name, rate in rates.items()}

    def __getitem__(self, name: str) -> Stream:
        return self.streams[name]

    def reset(self) -> None:
        self.streams = {name: Stream(s.rate) for name, s in self.streams.items()}

    def print_live(self) -> None:
        live = " ".join(f"{n}={fmt_us(s.pct(50))}/{fmt_us(s.pct(95))}" for n, s in self.streams.items())
        print(f"[{self.role}] {live} (p50/p95)")

    def print_report(self) -> None:
        print(f"\n[{self.role}] results:")
        for name, s in self.streams.items():
            several = len(s.arrived_us) > 1
            # Mean change in latency between consecutive samples (RFC 3550, unsmoothed).
            jitter = float(np.mean(np.abs(np.diff(s.latency_us)))) if several else None
            max_gap = float(np.max(np.diff(s.arrived_us))) if several else None
            hz = (len(s.arrived_us) - 1) * 1e6 / (s.arrived_us[-1] - s.arrived_us[0]) if several else None
            lost = None
            if s.rate is not None and several:
                # Capture times are one period apart when nothing is lost.
                sent_us = np.array(s.arrived_us) - np.array(s.latency_us)
                lost = int(np.sum(np.maximum(np.rint(np.diff(sent_us) * s.rate / 1e6) - 1, 0)))
            print(
                f"  {name:<8} n={len(s.latency_us):<6}"
                f" p50={fmt_us(s.pct(50)):>9} p95={fmt_us(s.pct(95)):>9}"
                f" p99={fmt_us(s.pct(99)):>9} max={fmt_us(s.pct(100)):>9}"
                f" jitter={fmt_us(jitter):>9} max_gap={fmt_us(max_gap):>9}"
                f" hz={'-' if hz is None else format(hz, '.1f'):>6} lost={'-' if lost is None else lost}"
            )
