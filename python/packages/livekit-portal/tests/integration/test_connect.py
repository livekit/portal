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

from livekit.portal import Operator, PortalError, Robot

from .conftest import API_KEY, API_SECRET, BASIC, URL, wait_for


async def test_connect_and_its_errors(pair):
    robot = Robot(BASIC)
    pair._peers.append(robot)
    with pytest.raises(PortalError.Room, match="canUpdateOwnMetadata"):
        await robot.connect(URL, pair.token("robot", can_update_own_metadata=False))
    op = await pair.add(Operator(), "operator", find=False)
    with pytest.raises(PortalError.NoRobot):
        await op.find_robot_participant(timeout=0.5)

    await robot.connect(URL, pair.token("robot"))
    assert (robot.identity, robot.room_name) == ("robot", pair.room)
    with pytest.raises(PortalError.AlreadyConnected):
        await robot.connect(URL, pair.token("robot"))
    found = await op.find_robot_participant()
    assert found is op.get_robot_participant() and found.identity == "robot"
    assert op.is_time_synced()


async def test_a_peer_the_server_removes_hears_why_and_can_connect_again(pair):
    from livekit import api

    robot = await pair.start_robot()
    reasons = []
    robot.on_disconnected(reasons.append)
    async with api.LiveKitAPI(URL, API_KEY, API_SECRET) as lk:
        await lk.room.remove_participant(api.RoomParticipantIdentity(room=pair.room, identity="robot"))
    assert await wait_for(lambda: reasons)
    assert reasons == ["PARTICIPANT_REMOVED"]
    await robot.connect(URL, pair.token("robot"))
    assert robot.identity == "robot"
