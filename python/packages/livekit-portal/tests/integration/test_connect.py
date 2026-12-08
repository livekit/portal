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

from .conftest import _make_token, identities, new_room, wait_for, BASIC, URL

pytestmark = pytest.mark.asyncio


async def test_connect_fails_without_metadata_grant():
    room = new_room()
    robot = Robot(BASIC)
    with pytest.raises(PortalError.Room, match="canUpdateOwnMetadata"):
        await robot.connect(URL, _make_token("robot", room, can_update_own_metadata=False))
    await robot.connect(URL, _make_token("robot", room))
    assert robot.identity == "robot"
    await robot.disconnect()


async def test_connecting_twice_is_refused(pair):
    await pair.start()
    with pytest.raises(PortalError.AlreadyConnected):
        await pair.robot.connect(URL, pair.token("robot"))
    with pytest.raises(PortalError.AlreadyConnected):
        await pair.operator.connect(URL, pair.token("operator"))


async def test_an_operator_can_arrive_before_the_robot(pair):
    op = await pair.add(Operator(), "operator", find=False)
    assert op.get_robot_participant() is None and not op.is_time_synced()
    with pytest.raises(PortalError.NoRobot):
        await op.find_robot_participant(timeout=0.5)
    with pytest.raises(PortalError.NoRobot):
        op.send_action({"a": 1.0})
    with pytest.raises(PortalError.NoRobot):
        await op.set_active_operator("operator")

    await pair.start_robot()
    found = await op.find_robot_participant()
    assert found.identity == "robot" and op.get_robot_participant() is found
    assert op.is_time_synced()
    assert await wait_for(lambda: identities(pair.robot.get_operator_participants()) == ["operator"])


async def test_a_peer_can_reconnect_after_disconnecting(pair):
    await pair.start()
    await pair.operator.disconnect()
    assert pair.operator.identity is None
    assert await wait_for(lambda: identities(pair.robot.get_operator_participants()) == [])

    await pair.operator.connect(URL, pair.token("operator"))
    assert (await pair.operator.find_robot_participant()).identity == "robot"
    assert await wait_for(lambda: identities(pair.robot.get_operator_participants()) == ["operator"])
