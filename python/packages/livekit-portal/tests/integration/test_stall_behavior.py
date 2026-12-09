# Copyright 2026 LiveKit, Inc.
#
# Licensed under the Apache License, Version 2.0 (the "License");
# you may not use this file except in compliance with the License.
# You may obtain a copy of the License at
#
#     http://www.apache.org/licenses/LICENSE-2.0
#
# Unless required by applicable law or agreed to in writing, software
# distributed under the License is distributed on an "AS IS" BASIS,
# WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
# See the License for the specific language governing permissions and
# limitations under the License.

from __future__ import annotations


from livekit.portal import Source

from .conftest import H, W, frame, group, pump, schema, video


MAX_AGE_MS = 300


def _robot(behavior: str | None, camera: bool = False, **stale) -> dict:
    options = {"max_age_ms": MAX_AGE_MS, **stale}
    if behavior is not None:
        options["stall_behavior"] = behavior
    arm = group("arm", {"j": "f32"}, rate=50)
    if camera:
        return schema([arm], videos=[video("cam", rate=30, **options)])
    return schema([arm, group("base", {"vx": "f32", "on": "bool", "n": "u8"}, rate=10, **options)])


class Stream:
    def __init__(self, pair, camera: bool = False) -> None:
        self.pair, self.camera, self.stalled, self.i = pair, camera, False, 0

    def tick(self) -> None:
        self.i += 1
        robot = self.pair.robot
        robot.send_state({"j": float(self.i)}, group="arm")
        if self.stalled:
            return
        if self.camera:
            robot.send_video_frame("cam", frame(200))
        else:
            robot.send_state({"vx": 1.5, "on": True, "n": 7}, group="base")

    async def until(self, done, timeout_s: float = 10.0) -> bool:
        return await pump(self.tick, done, timeout_s=timeout_s)

    async def run(self, seconds: float) -> None:
        await pump(self.tick, lambda: False, timeout_s=seconds)


class Drops:
    """Observations a view skipped since the last `clear`, from the metrics."""

    def __init__(self, peer) -> None:
        self._peer = peer
        self.clear()

    def _total(self) -> int:
        return self._peer.get_metrics().sync.observations_dropped

    def clear(self) -> None:
        self._base = self._total()

    def __len__(self) -> int:
        return self._total() - self._base


async def _start(pair, behavior, camera: bool = False, **stale):
    pair.schema = _robot(behavior, camera, **stale)
    await pair.start()
    observations, drops = [], Drops(pair.operator)
    pair.operator.on_observation(observations.append)
    stream = Stream(pair, camera)
    assert await stream.until(lambda: observations), "no observation while everything streams"
    assert observations[-1].groups["arm"].source == Source.LIVE
    # Ticks before the first sample of the other stream had nothing to pair
    # with and were dropped, whatever the behavior. Those are not the test's.
    drops.clear()
    return stream, observations, drops


async def test_drop_skips_the_observation_and_says_why(pair):
    stream, observations, drops = await _start(pair, "drop")
    stream.stalled = True
    assert await stream.until(lambda: drops)

    before = len(observations)
    await stream.run(0.5)
    assert len(observations) == before
    sync = pair.operator.get_metrics().sync
    assert len(drops) > 0 and sync.held_observations_emitted == 0

    stream.stalled = False
    assert await stream.until(lambda: len(observations) > before), "no recovery"
    assert observations[-1].groups["base"].source == Source.LIVE


async def test_hold_delivers_the_last_sample_marked_held(pair):
    stream, observations, drops = await _start(pair, "hold")
    stream.stalled = True
    held = lambda: observations[-1].groups["base"].source == Source.HELD  # noqa: E731
    assert await stream.until(held)
    obs = observations[-1]
    base = obs.groups["base"]
    assert base.values == {"vx": 1.5, "on": True, "n": 7}
    assert obs.timestamp_us - base.timestamp_us > MAX_AGE_MS * 1000
    assert obs.groups["arm"].source == Source.LIVE
    assert obs.groups["arm"].timestamp_us == obs.timestamp_us
    assert len(drops) == 0
    assert pair.operator.get_metrics().sync.held_observations_emitted > 0

    stream.stalled = False
    assert await stream.until(lambda: observations[-1].groups["base"].source == Source.LIVE)


async def test_omit_delivers_zeros_marked_omitted(pair):
    stream, observations, drops = await _start(pair, "omit")
    stream.stalled = True
    omitted = lambda: observations[-1].groups["base"].source == Source.OMITTED  # noqa: E731
    assert await stream.until(omitted)
    obs = observations[-1]
    assert obs.groups["base"].values == {"vx": 0.0, "on": False, "n": 0}
    assert obs.groups["base"].values["on"] is False
    assert obs.groups["arm"].source == Source.LIVE and obs.state["j"] > 0
    assert len(drops) == 0

    stream.stalled = False
    assert await stream.until(lambda: observations[-1].groups["base"].source == Source.LIVE)
    assert observations[-1].groups["base"].values == {"vx": 1.5, "on": True, "n": 7}


async def test_a_sample_within_max_age_is_live_however_slow_the_group(pair):
    stream, observations, drops = await _start(pair, "drop", max_age_ms=2_000)
    count = len(observations)
    stream.stalled = True
    await stream.run(1.0)
    assert len(observations) > count + 5
    assert len(drops) == 0
    assert all(o.groups["base"].source == Source.LIVE for o in observations)


async def test_a_held_group_never_heard_from_has_nothing_to_deliver(pair):
    pair.schema = _robot("hold")
    await pair.start()
    observations, drops = [], Drops(pair.operator)
    pair.operator.on_observation(observations.append)
    stream = Stream(pair)
    stream.stalled = True
    assert await stream.until(lambda: len(drops) >= 3)
    assert observations == []


async def test_omit_does_not_wait_for_a_group_never_heard_from(pair):
    pair.schema = _robot("omit")
    await pair.start()
    stream = Stream(pair)
    stream.stalled = True
    assert await stream.until(lambda: pair.operator.get_observation())
    base = pair.operator.get_observation().groups["base"]
    assert (base.source, base.values) == (Source.OMITTED, {"vx": 0.0, "on": False, "n": 0})


async def test_a_stalled_camera_is_held(pair):
    stream, observations, drops = await _start(pair, "hold", camera=True)
    last_live = lambda: [o for o in observations if o.frames["cam"].source == Source.LIVE][-1]  # noqa: E731
    stream.stalled = True
    assert await stream.until(lambda: observations[-1].frames["cam"].source == Source.HELD)
    held = observations[-1].frames["cam"]
    assert held.timestamp_us == last_live().frames["cam"].timestamp_us
    assert held.data == last_live().frames["cam"].data
    assert observations[-1].timestamp_us - held.timestamp_us > MAX_AGE_MS * 1000
    assert observations[-1].groups["arm"].source == Source.LIVE
    assert len(drops) == 0


async def test_a_stalled_camera_is_omitted_as_a_placeholder(pair):
    stream, observations, drops = await _start(pair, "omit", camera=True)
    # The first observations may hold a placeholder: the camera's size is
    # declared, so they do not wait for its first frame.
    assert await stream.until(lambda: observations[-1].frames["cam"].source == Source.LIVE)
    live = observations[-1].frames["cam"]
    stream.stalled = True
    assert await stream.until(lambda: observations[-1].frames["cam"].source == Source.OMITTED)
    placeholder = observations[-1].frames["cam"]
    assert (placeholder.width, placeholder.height) == (W, H)
    assert len(placeholder.data) == W * H * 3 and placeholder.data != live.data
    assert observations[-1].groups["arm"].source == Source.LIVE
    assert len(drops) == 0
    assert pair.operator.get_metrics().sync.frames_omitted["cam"] > 0
    assert pair.operator.get_video_frame("cam").source == Source.LIVE

    stream.stalled = False
    assert await stream.until(lambda: observations[-1].frames["cam"].source == Source.LIVE)


async def test_omit_on_a_camera_never_heard_from_uses_its_declared_size(pair):
    pair.schema = schema(
        [group("arm", {"j": "f32"}, rate=50)],
        videos=[video("front", stall_behavior="omit", width=W, height=H)],
    )
    await pair.start()
    send = lambda: pair.robot.send_state({"j": 1.0})  # noqa: E731
    assert await pump(send, lambda: pair.operator.get_observation())
    picture = pair.operator.get_observation().frames["front"]
    assert (picture.source, picture.timestamp_us) == (Source.OMITTED, 0)
    assert (picture.width, picture.height) == (W, H)
