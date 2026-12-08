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
import time

import pytest

from livekit.portal import PROTOCOL_VERSION, Observer, Operator, TimeSyncSource

from .conftest import RawPeer, pump, wait_for

pytestmark = pytest.mark.asyncio

SKEW_US = 5_000_000
CLOCK_TOPIC = "portal_clock"


def _offset_error_us(robot, peer) -> int:
    # Sample the peer between two robot reads so the robot's clock brackets
    # it; the midpoint removes the time between the calls.
    before = robot.get_time_us()
    now = peer.get_time_us()
    after = robot.get_time_us()
    return abs(now - (before + after) // 2)


async def test_finding_the_robot_returns_synced_to_its_clock(pair):
    skew_us = SKEW_US
    pair.robot_kwargs = {"_clock_skew_us": skew_us}
    await pair.start()

    assert pair.operator.is_time_synced()
    m = pair.operator.get_metrics().time_sync
    assert m.synced and m.source == TimeSyncSource.PORTAL
    assert abs(m.offset_us - skew_us) < 50_000
    assert m.uncertainty_us is not None
    assert _offset_error_us(pair.robot, pair.operator) <= m.uncertainty_us + 5_000

    robot_m = pair.robot.get_metrics().time_sync
    assert robot_m.synced and robot_m.offset_us == 0 and robot_m.uncertainty_us == 0
    assert pair.robot.is_time_synced()
    assert abs(pair.robot.get_time_us() - (time.time_ns() // 1000 + skew_us)) < 50_000


async def test_a_clock_correction_is_not_jitter(pair):
    pair.robot_kwargs = {"_clock_skew_us": -SKEW_US}
    await pair.start()
    received = lambda: pair.operator.get_metrics().transport.states_received  # noqa: E731
    assert await pump(lambda: pair.robot.send_state({"j": 0.0}), lambda: received() >= 10)
    assert pair.operator.get_metrics().transport.state_jitter_us < 50_000


async def test_time_synced_fires_before_find_returns(pair):
    pair.robot_kwargs = {"_clock_skew_us": SKEW_US}
    await pair.start_robot()
    for peer in (Operator(), Observer()):
        synced = []
        peer.on_time_synced(lambda: synced.append(peer.get_time_us()))
        assert not peer.is_time_synced()
        await pair.add(peer, peer.role.name.lower())
        assert await wait_for(lambda: synced)
        assert _offset_error_us(pair.robot, peer) <= peer.get_metrics().time_sync.uncertainty_us + 5_000


async def test_rtt_comes_from_time_sync_and_a_reset_keeps_the_sync(pair):
    pair.robot_kwargs = {"_clock_skew_us": SKEW_US}
    await pair.start()
    assert await wait_for(lambda: pair.operator.get_metrics().rtt.pongs_received >= 4, timeout_s=5)
    rtt = pair.operator.get_metrics().rtt
    assert rtt.rtt_us_last is not None and rtt.pings_sent >= rtt.pongs_received
    assert pair.robot.get_metrics().rtt.pings_sent == 0

    before = pair.operator.get_metrics().time_sync
    pair.operator.reset_metrics()
    after = pair.operator.get_metrics().time_sync
    assert after.synced
    assert after.offset_us == before.offset_us
    assert pair.operator.get_metrics().rtt.pongs_received == 0


async def test_resyncs_after_robot_restarts(pair):
    pair.robot_kwargs = {"_clock_skew_us": SKEW_US}
    await pair.start()
    await pair.start_robot(_clock_skew_us=2 * SKEW_US)
    assert await wait_for(
        lambda: abs(pair.operator.get_metrics().time_sync.offset_us - 2 * SKEW_US) < 50_000,
        timeout_s=5,
    )


async def test_system_source_measures_the_offset_but_does_not_apply_it(pair):
    pair.robot_kwargs = {"_clock_skew_us": SKEW_US}
    pair.operator_kwargs = {"time_sync_source": "system"}
    await pair.start(claim=False)

    m = pair.operator.get_metrics().time_sync
    assert m.source == TimeSyncSource.SYSTEM
    assert m.synced and m.offset_us == 0
    assert await wait_for(
        lambda: pair.operator.get_metrics().time_sync.measured_offset_us is not None, timeout_s=3
    )
    measured = pair.operator.get_metrics().time_sync.measured_offset_us
    assert abs(measured - SKEW_US) < 50_000
    assert abs(pair.operator.get_time_us() - time.time_ns() // 1_000) < 50_000


async def test_portal_and_system_peers_share_a_room(pair):
    await pair.start()
    ran = []
    pair.robot.on_action(lambda a: ran.append(a.sender))
    lab = await pair.add(Operator(time_sync_source="system"), "lab")

    assert await pump(lambda: pair.operator.send_action({"a": 1.0}), lambda: "operator" in ran)
    await lab.set_active_operator("lab")
    assert await pump(lambda: lab.send_action({"a": 2.0}), lambda: "lab" in ran)


async def test_pings_go_only_to_the_robot(pair):
    await pair.start()
    listener = RawPeer(
        pair.room,
        "listener",
        attributes={"lk.portal.role": "operator", "lk.portal.version": PROTOCOL_VERSION},
    )
    try:
        await listener.connect()
        assert await wait_for(lambda: pair.operator.get_metrics().rtt.pongs_received >= 4, timeout_s=5)
        await asyncio.sleep(1.5)
        assert listener.payloads(CLOCK_TOPIC) == []
    finally:
        await listener.disconnect()

