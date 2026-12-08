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
import json

import pytest

from livekit.portal import PROTOCOL_VERSION, Keypoint, Operator, PortalError

from .conftest import identities, wait_for, RawPeer

pytestmark = pytest.mark.asyncio

KEYPOINT_TOPIC = "portal_keypoint"
SKEW_US = 5_000_000


async def _room(pair):
    await pair.start()
    op2 = await pair.add(Operator(), "op2")
    obs = await pair.observer()
    peers = {"robot": pair.robot, "operator": pair.operator, "op2": op2, "observer": obs}
    heard: dict[str, list[Keypoint]] = {name: [] for name in peers}
    for name, peer in peers.items():
        peer.on_keypoint(lambda kp, name=name: heard[name].append(kp))
    assert await wait_for(lambda: identities(pair.robot.get_observer_participants()) == ["observer"])
    assert await wait_for(lambda: {"operator", "op2"} <= set(identities(pair.robot.get_operator_participants())))
    assert await wait_for(lambda: "observer" in identities(pair.operator.get_observer_participants()))
    return peers, heard


async def test_every_role_hears_the_same_keypoint(pair):
    peers, heard = await _room(pair)
    present = await pair.operator.send_keypoint(
        "recording", {"task_description": "pick the blue cube"}, timestamp_us=1234
    )
    assert present == ["observer"]
    assert await wait_for(lambda: all(heard.values()))
    expected = Keypoint("recording", {"task_description": "pick the blue cube"}, 1234, "operator")
    for name, kps in heard.items():
        assert kps == [expected], name


async def test_robot_and_observer_can_send(pair):
    peers, heard = await _room(pair)
    await pair.robot.send_keypoint("subtask", {"subtask_description": "grasp"})
    await peers["observer"].send_keypoint("idle")
    assert await wait_for(lambda: len(heard["op2"]) == 2)
    by_type = {kp.type: kp for kp in heard["op2"]}
    assert by_type["subtask"].sender == "robot"
    assert (by_type["idle"].sender, by_type["idle"].payload) == ("observer", {})


async def test_default_timestamp_is_on_the_robot_clock(pair):
    pair.robot_kwargs = {"_clock_skew_us": SKEW_US}
    heard = []
    await pair.start()
    pair.robot.on_keypoint(lambda kp: heard.append(kp))

    await pair.operator.send_keypoint("recording", {"task_description": "t"})
    robot_now = pair.robot.get_time_us()

    assert await wait_for(lambda: heard)
    assert abs(robot_now - heard[0].timestamp_us) < 50_000


async def test_burst_arrives_in_order(pair):
    heard = []
    await pair.start()
    pair.robot.on_keypoint(lambda kp: heard.append(kp.payload["i"]))
    for i in range(200):
        await pair.operator.send_keypoint("tick", {"i": i})
    assert await wait_for(lambda: len(heard) == 200, timeout_s=10)
    assert heard == list(range(200))


async def test_rich_payloads_roundtrip(pair):
    heard = []
    await pair.start()
    pair.robot.on_keypoint(lambda kp: heard.append(kp.payload))
    payload = {"text": "ünïcödé 🤖", "nested": {"xs": [1, 2.5, None], "ok": True}}
    assert await pair.operator.send_keypoint("note", payload) == []
    assert await wait_for(lambda: heard)
    assert heard[0] == payload


async def test_oversize_payload_fails_loudly(pair):
    await pair.start()
    with pytest.raises(PortalError.Room, match="exceeds the negotiated maximum message size"):
        await pair.operator.send_keypoint("blob", {"data": "x" * 200_000})


async def test_strangers_and_garbage_are_ignored(pair):
    heard = []
    await pair.start()
    pair.robot.on_keypoint(lambda kp: heard.append(kp.sender))
    stranger = RawPeer(pair.room, "stranger")
    peer = RawPeer(
        pair.room, "raw-op", attributes={"lk.portal.role": "operator", "lk.portal.version": PROTOCOL_VERSION}
    )
    try:
        await stranger.connect()
        await peer.connect()
        assert await wait_for(lambda: "raw-op" in identities(pair.robot.get_operator_participants()))
        good = json.dumps({"type": "idle", "payload": {}, "timestamp_us": 1}).encode()

        await stranger.publish(KEYPOINT_TOPIC, good)
        await peer.publish(KEYPOINT_TOPIC, b"not json")
        await peer.publish(KEYPOINT_TOPIC, good)

        assert await wait_for(lambda: heard)
        await asyncio.sleep(0.3)
        assert heard == ["raw-op"]
    finally:
        await stranger.disconnect()
        await peer.disconnect()
