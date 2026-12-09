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

import asyncio
import bisect
from collections import Counter

import pytest

from livekit.portal import Observer, PortalError, Source, View

from .conftest import H, W, frame, group, pump, schema, video, wait_for


ROBOT = schema(
    [group("arm", {"j1": "f32", "j2": "f32"}, rate=50), group("base", {"vx": "f64"}, rate=10)],
    videos=[video("front", rate=30)],
    views=[
        {"name": "fast", "rate": 50, "include": ["arm"]},
        {"name": "policy", "rate": 10, "include": ["arm", "base", "front"]},
    ],
)
SECONDS = 3


async def _run_robot(robot, seconds: float = SECONDS) -> None:
    loop = asyncio.get_running_loop()
    start, i, picture = loop.time(), 0, frame()
    while loop.time() - start < seconds:
        i += 1
        robot.send_state({"j1": float(i), "j2": 0.5, "vx": float(i)})
        robot.send_video_frame("front", picture)
        await asyncio.sleep(0.01)


def _rate(count: int) -> float:
    return count / SECONDS


def _ceiling(rate: float) -> float:
    # Thinning lets samples through 0.8 periods apart, plus one at the window's edge.
    return rate * 1.25 + 1 / SECONDS


async def test_one_run_is_thinned_per_group_ticked_per_view_and_synced_as_of(pair):
    pair.schema = ROBOT
    await pair.start()
    pair.operator.add_view("mine", rate=5, include=["base"])
    states, observations, seen = [], [], Counter()
    pair.operator.on_state(states.append)
    pair.operator.on_observation(lambda o: seen.update([o.view]))
    pair.operator.on_observation(observations.append, view="policy")
    await _run_robot(pair.robot)

    heard = Counter(s.group for s in states)
    sent = pair.robot.get_metrics().transport
    assert 10 * SECONDS <= sent.frames_sent["front"] <= 37.5 * SECONDS + 1
    # Both groups together: 50 + 10 Hz, or up to 62.5 + 12.5.
    assert 60 * 0.8 <= _rate(sent.states_sent) <= 75.5
    # Lossy, and the first samples precede the subscription: a floor well
    # under the rate, a ceiling right at what thinning allows.
    assert 30 <= _rate(heard["arm"]) <= _ceiling(50), heard
    assert 6 <= _rate(heard["base"]) <= _ceiling(10), heard

    assert 30 <= _rate(seen["fast"]) <= _ceiling(50), seen
    assert 6 <= _rate(seen["policy"]) <= _ceiling(10), seen
    assert 3 <= _rate(seen["mine"]) <= _ceiling(5), seen
    assert pair.operator.get_metrics().sync.observations_emitted == sum(seen.values())

    assert len(observations) >= 6 * SECONDS
    stamps = {
        name: sorted(s.timestamp_us for s in states if s.group == name) for name in ("arm", "base")
    }
    for obs in observations:
        assert set(obs.groups) == {"arm", "base"} and set(obs.frames) == {"front"}
        assert obs.groups["arm"].timestamp_us == obs.timestamp_us
        assert obs.frames["front"].timestamp_us <= obs.timestamp_us
        assert (obs.frames["front"].width, obs.frames["front"].height) == (W, H)
        for name, sample in obs.groups.items():
            assert sample.source == Source.LIVE
            at_or_before = bisect.bisect_right(stamps[name], obs.timestamp_us)
            assert sample.timestamp_us == stamps[name][at_or_before - 1], name
    times = [o.timestamp_us for o in observations]
    assert times == sorted(set(times)), "in order, never the same tick twice"


async def test_without_views_the_default_view_holds_everything(pair):
    pair.schema = schema(
        [group("arm", {"j": "f32"}, rate=50), group("base", {"vx": "f32"}, rate=10)],
        videos=[video("front")],
    )
    await pair.start()
    assert pair.operator.get_views() == [View("default", 50.0, ["arm", "base", "front"])]

    def send():
        pair.robot.send_state({"j": 1.0, "vx": 2.0})
        pair.robot.send_video_frame("front", frame())

    assert await pump(send, lambda: pair.operator.get_observation())
    obs = pair.operator.get_observation()
    assert obs.view == "default" and obs.state == {"j": 1.0, "vx": 2.0}
    assert set(obs.frames) == {"front"}
    assert pair.operator.get_observation("default").view == "default"


async def test_an_empty_views_list_leaves_only_the_raw_streams(pair):
    pair.schema = schema(
        [group("arm", {"j": "f32"}, rate=50)], videos=[video("front")], views=[]
    )
    await pair.start()
    op = pair.operator
    assert op.get_views() == []
    observations, states, frames = [], [], []
    op.on_observation(observations.append)
    op.set_raw_state(True)
    op.on_state(states.append)
    op.on_video_frame("front", lambda track, f: frames.append((track, f)))

    def send():
        pair.robot.send_state({"j": 1.0})
        pair.robot.send_video_frame("front", frame(200))

    assert await pump(send, lambda: states and frames)
    assert states[0].values == {"j": 1.0}
    track, picture = frames[0]
    assert (track, picture.width, picture.height, picture.source) == ("front", W, H, Source.LIVE)
    assert op.get_video_frame("front").timestamp_us >= picture.timestamp_us
    assert op.get_state("arm") is not None
    assert observations == [] and op.get_observation() is None
    assert op.get_metrics().sync.observations_dropped == 0
    assert op.get_metrics().sync.observations_emitted == 0


async def test_a_peer_receives_only_the_groups_it_reads(pair):
    pair.schema = schema(
        [group("arm", {"j": "f32"}, rate=50), group("base", {"vx": "f32"}, rate=50)],
        views=[{"name": "fast", "rate": 50, "include": ["arm"]}],
    )
    await pair.start()
    send = lambda: pair.robot.send_state({"j": 1.0, "vx": 2.0})  # noqa: E731
    assert await pump(send, lambda: pair.operator.get_state("arm"))
    await pump(send, lambda: False, timeout_s=0.5)
    assert pair.operator.get_state("base") is None

    # `on_state` alone does not ask for more groups; `set_raw_state` does.
    pair.operator.on_state(lambda s: None)
    await pump(send, lambda: False, timeout_s=0.5)
    assert pair.operator.get_state("base") is None
    pair.operator.set_raw_state(True)
    assert await pump(send, lambda: pair.operator.get_state("base"))


async def test_views_can_be_added_replaced_and_removed(pair):
    pair.schema = ROBOT
    await pair.start()
    op = pair.operator
    fast, policy = op.get_views()
    assert (fast.name, policy.name) == ("fast", "policy")
    send = lambda: pair.robot.send_state({"j1": 1.0, "j2": 2.0, "vx": 3.0})  # noqa: E731

    op.add_view("mine", rate=5, include=["base"])
    assert op.get_views() == [fast, policy, View("mine", 5.0, ["base"])]
    assert await pump(send, lambda: op.get_observation("mine"))
    assert op.get_observation("mine").state == {"vx": 3.0}

    assert op.get_observation("policy") is None
    op.add_view("policy", rate=10, include=["arm", "base"])
    assert [v.name for v in op.get_views()] == ["fast", "mine", "policy"]
    assert await pump(send, lambda: op.get_observation("policy"))
    assert op.get_observation("policy").frames == {}

    op.remove_view("policy")
    op.remove_view("mine")
    assert op.get_views() == [fast, policy]
    seen = []
    op.on_observation(lambda o: seen.append(o.view))
    await pump(send, lambda: False, timeout_s=0.5)
    assert set(seen) == {"fast"}


async def test_invalid_views_are_refused(pair):
    pair.schema = ROBOT
    await pair.start()
    op = pair.operator
    with pytest.raises(PortalError.InvalidView, match="'leg' is neither a state group nor a camera"):
        op.add_view("bad", rate=5, include=["leg"])
    with pytest.raises(PortalError.InvalidView, match="`include` is empty"):
        op.add_view("bad", rate=5, include=[])
    with pytest.raises(PortalError.InvalidView, match="`rate` must be from 0.01 to 10000"):
        op.add_view("bad", rate=0, include=["arm"])
    with pytest.raises(PortalError.UnknownView):
        op.remove_view("bad")
    with pytest.raises(PortalError.UnknownView):
        op.remove_view("fast")
    assert [v.name for v in op.get_views()] == ["fast", "policy"]


async def test_a_view_needs_the_robot_to_be_found(pair):
    pair.schema = ROBOT
    await pair.start_robot()
    peer = Observer()
    with pytest.raises(PortalError.NoRobot):
        peer.add_view("mine", rate=10, include=["base"])
    await pair.add(peer, "observer")
    peer.add_view("mine", rate=10, include=["base"])
    assert [v.name for v in peer.get_views()] == ["fast", "policy", "mine"]


async def test_callbacks_by_view_and_for_every_view(pair):
    pair.schema = ROBOT
    await pair.start()
    every, fast = [], []
    pair.operator.on_observation(lambda o: every.append(o.view))
    pair.operator.on_observation(lambda o: fast.append(o.view), view="fast")
    pair.operator.add_view("slow", rate=5, include=["arm"])
    send = lambda: pair.robot.send_state({"j1": 1.0, "j2": 2.0})  # noqa: E731
    assert await pump(send, lambda: "slow" in every and len(fast) >= 5)
    assert set(fast) == {"fast"} and set(every) == {"fast", "slow"}
    assert pair.operator.get_observation().view == "fast"


async def test_frames_beyond_a_cameras_rate_are_skipped(pair):
    pair.schema = schema([], videos=[video("slow", rate=5)], views=[])
    await pair.start()
    frames = []
    pair.operator.on_video_frame("slow", lambda track, f: frames.append(f.timestamp_us))
    await pump(lambda: pair.robot.send_video_frame("slow", frame()), lambda: False, timeout_s=2)
    assert 8 <= pair.robot.get_metrics().transport.frames_sent["slow"] <= 13
    assert await wait_for(lambda: len(frames) >= 3)
    gaps = [b - a for a, b in zip(frames, frames[1:])]
    assert min(gaps) >= 0.8 * 200_000


async def test_a_view_ticks_on_the_stream_it_names(pair):
    pair.schema = schema(
        [group("arm", {"j1": "f32", "j2": "f32"}, rate=50, stall_behavior="hold")],
        videos=[video("front", rate=30)],
        views=[
            {"name": "by_arm", "rate": 10, "include": ["arm", "front"]},
            {"name": "by_cam", "rate": 10, "include": ["arm", "front"], "tick": "front"},
        ],
    )
    await pair.start()
    op = pair.operator
    assert [(v.name, v.tick) for v in op.get_views()] == [("by_arm", None), ("by_cam", "front")]
    pair.robot.send_state({"j1": 1.0, "j2": 2.0})
    send = lambda: pair.robot.send_video_frame("front", frame())  # noqa: E731
    assert await pump(send, lambda: op.get_observation("by_cam"))
    assert op.get_observation("by_arm") is None

    op.add_view("mine", rate=10, include=["arm", "front"], tick="front")
    assert await pump(send, lambda: op.get_observation("mine"))
    with pytest.raises(PortalError.InvalidView, match="not in `include`"):
        op.add_view("bad", rate=10, include=["arm"], tick="front")
