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

from livekit.portal import PROTOCOL_VERSION, Operator, PortalError, Role
from livekit.portal import livekit_portal_ffi as ffi

from .conftest import identities, wait_for, RawPeer


KEYPOINT = json.dumps({"type": "idle", "payload": {}, "timestamp_us": 1}).encode()
STEER = "portal.set_active_operator"


def _claim(role: str, version: str | None) -> dict:
    attributes = {"lk.portal.role": role}
    if version is not None:
        attributes["lk.portal.version"] = version
    return attributes


async def test_a_peer_announces_itself_in_its_attributes(pair):
    assert PROTOCOL_VERSION == "4"
    await pair.start()
    observer = await pair.observer()
    raw = RawPeer(pair.room, "watcher")
    try:
        await raw.connect()
        attributes = lambda who: dict(raw.room.remote_participants[who].attributes)  # noqa: E731
        assert await wait_for(lambda: attributes("robot").get("lk.portal.active_operator"))
        assert attributes("robot") == {
            "lk.portal.role": "robot",
            "lk.portal.version": "4",
            "lk.portal.active_operator": "operator",
            "lk.portal.schema": ffi.schema_name(pair.robot.get_raw_schema()),
        }
        # Every operator and observer stores a schema, even with no meta and no RPCs.
        for peer in (pair.operator, observer):
            role = peer.role.name.lower()
            assert attributes(role) == {
                "lk.portal.role": role,
                "lk.portal.version": "4",
                "lk.portal.schema": ffi.schema_name(peer.get_raw_schema()),
            }
        assert ffi.schema_name(observer.get_robot_participant().get_raw_schema()) == attributes("robot")["lk.portal.schema"]
    finally:
        await raw.disconnect()


@pytest.mark.parametrize("version", [None, "3", "5"], ids=["missing", "older", "newer"])
async def test_an_operator_on_another_version_is_a_stranger(pair, version):
    await pair.start()
    heard = []
    pair.robot.on_keypoint(lambda kp: heard.append(kp.sender))
    raw = RawPeer(pair.room, "old-operator", attributes=_claim("operator", version))
    try:
        await raw.connect()
        with pytest.raises(Exception, match="only operators and observers"):
            await raw.room.local_participant.perform_rpc(
                destination_identity="robot", method=STEER, payload="old-operator", response_timeout=5.0
            )
        await raw.publish("portal_keypoint", KEYPOINT)
        await pair.operator.send_keypoint("mark")
        assert await wait_for(lambda: heard)
        await asyncio.sleep(0.3)
        assert heard == ["operator"]
        assert identities(pair.robot.get_participants(), Role.OPERATOR) == ["operator"] and identities(pair.operator.get_participants(), Role.OPERATOR) == []
        assert pair.robot.get_active_operator() == "operator"
    finally:
        await raw.disconnect()


async def test_a_peer_on_this_version_is_accepted(pair):
    await pair.start()
    heard = []
    pair.robot.on_keypoint(lambda kp: heard.append(kp.sender))
    raw = RawPeer(pair.room, "raw-operator", attributes=_claim("operator", PROTOCOL_VERSION))
    try:
        await raw.connect()
        assert await wait_for(lambda: "raw-operator" in identities(pair.robot.get_participants(), Role.OPERATOR))
        await raw.publish("portal_keypoint", KEYPOINT)
        assert await wait_for(lambda: heard == ["raw-operator"])
        await raw.room.local_participant.perform_rpc(
            destination_identity="robot", method=STEER, payload="raw-operator", response_timeout=5.0
        )
        assert pair.robot.get_active_operator() == "raw-operator"
    finally:
        await raw.disconnect()


@pytest.mark.parametrize("version", [None, "3"], ids=["missing", "older"])
async def test_a_robot_on_another_version_is_not_found(pair, version):
    attributes = {**_claim("robot", version), "lk.portal.schema": "portal/0011223344556677"}
    raw = RawPeer(pair.room, "old-robot", attributes=attributes)
    try:
        await raw.connect()
        op = await pair.add(Operator(), "operator", find=False)
        with pytest.raises(PortalError.NoRobot):
            await op.find_robot_participant(timeout=1.0)
        assert op.get_robot_participant() is None
    finally:
        await raw.disconnect()
