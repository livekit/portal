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

import pytest

from .conftest import FOREVER_MS, frame, group, pump, schema, video, wait_for

pytestmark = pytest.mark.asyncio

SKEW_US = 5_000_000
ROBOT = schema(
    [group("arm", {"j": "f32"}, rate=200, max_age_ms=FOREVER_MS)],
    [group("arm", {"a": "f32"}, rate=200, max_age_ms=500)],
    videos=[video("cam")],
    views=[{"name": "state", "rate": 200, "include": ["arm"]}],
)


async def _start(pair) -> None:
    pair.schema = ROBOT
    pair.robot_kwargs = {"_clock_skew_us": SKEW_US}
    await pair.start()


async def test_default_action_timestamp_is_on_the_robot_clock(pair):
    await _start(pair)
    received = []
    pair.robot.on_action(lambda a: received.append((a.timestamp_us, pair.robot.get_time_us())))
    assert await pump(lambda: pair.operator.send_action({"a": 1.0}), lambda: received)
    sent_ts, robot_now = received[0]
    assert 0 <= robot_now - sent_ts < 100_000
    assert pair.robot.get_metrics().transport.actions_dropped_stale == 0


async def test_default_state_and_frame_timestamps_are_the_robots_now(pair):
    await _start(pair)
    states, frames = [], []
    pair.operator.on_state(lambda s: states.append(s.timestamp_us))
    pair.operator.on_video_frame("cam", lambda track, f: frames.append(f.timestamp_us))

    def send():
        pair.robot.send_state({"j": 0.5})
        pair.robot.send_video_frame("cam", frame())

    assert await pump(send, lambda: len(states) >= 20 and frames)
    assert all(b > a for a, b in zip(states, states[1:])), "strictly increasing"
    now = pair.robot.get_time_us()
    assert 0 <= now - states[-1] < 500_000
    assert 0 <= now - frames[-1] < 1_000_000
    assert 0 <= pair.operator.get_time_us() - states[-1] < 500_000


async def test_explicit_timestamps_pass_through(pair):
    await _start(pair)
    received = []
    pair.robot.on_action(received.append)
    ts = pair.robot.get_time_us() + 250_000
    replies = iter(range(654_321, 10**9, 50_000))
    sent = []

    def send():
        sent.append(next(replies))
        pair.operator.send_action({"a": 1.0}, timestamp_us=ts, in_reply_to_ts_us=sent[-1])

    assert await pump(send, lambda: received)
    assert received[0].timestamp_us == ts and received[0].in_reply_to_ts_us in sent


async def test_in_reply_to_is_the_exact_observation_timestamp(pair):
    await _start(pair)
    actions, answered = [], set()
    pair.robot.on_action(lambda a: actions.append(a.in_reply_to_ts_us))

    def tick():
        pair.robot.send_state({"j": 0.5})
        obs = pair.operator.get_observation()
        if obs is not None:
            assert obs.timestamp_us == obs.groups["arm"].timestamp_us
            answered.add(obs.timestamp_us)
            pair.operator.send_action({"a": 1.0}, in_reply_to_ts_us=obs.timestamp_us)

    assert await pump(tick, lambda: actions)
    assert actions[0] in answered
    assert await wait_for(lambda: pair.robot.get_metrics().policy.correlated_received > 0)
    assert await wait_for(lambda: pair.robot.get_metrics().policy.e2e_us_p50 is not None)
    assert 0 < pair.robot.get_metrics().policy.e2e_us_p50 < 2_000_000
