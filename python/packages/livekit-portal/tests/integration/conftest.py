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

"""Needs a server with `enable_participant_data_blob: true`:

    LIVEKIT_URL=ws://localhost:7880 pytest tests -n 4
"""
from __future__ import annotations

import asyncio
import datetime
import os
import pathlib
import time
from typing import Any, Callable, Optional

import numpy as np
import pytest

from livekit.portal import Observer, Operator, Robot


# Skipped without `LIVEKIT_URL`, so a bare `pytest` never hits a server.
URL = os.environ.get("LIVEKIT_URL")
API_KEY = os.environ.get("LIVEKIT_API_KEY", "devkey")
API_SECRET = os.environ.get("LIVEKIT_API_SECRET", "secret")


# Derived, not listed: a file missing from a list would run without a server.
collect_ignore = (
    [] if URL else sorted(p.name for p in pathlib.Path(__file__).parent.glob("test_*.py"))
)

W, H = 64, 48
FOREVER_MS = 600_000


def group(name: str, fields: dict, rate: float = 30, **options: Any) -> dict:
    return {
        "group": name,
        "rate": rate,
        "fields": [{"name": n, "dtype": d} for n, d in fields.items()],
        **options,
    }


def video(name: str, codec: str = "vp8", rate: float = 30, **options: Any) -> dict:
    return {"name": name, "codec": codec, "rate": rate, "width": W, "height": H, **options}


def schema(state=(), action=(), **sections: Any) -> dict:
    return {"version": 2, "state": list(state), "action": list(action), **sections}


BASIC = schema([{"name": "j", "dtype": "f32"}], [{"name": "a", "dtype": "f32"}])


def frame(value: int = 128, width: int = W, height: int = H) -> np.ndarray:
    return np.full((height, width, 3), value, dtype=np.uint8)


def new_room(prefix: str = "test") -> str:
    return f"{prefix}-{int(time.time() * 1000)}-{os.urandom(2).hex()}"


def identities(participants, role: Any = None) -> list:
    """With `role`, only the participants of that role."""
    return [p.identity for p in participants if role is None or p.role == role]


async def wait_for(
    predicate,
    timeout_s: float = 15.0,
    interval_s: float = 0.05,
) -> bool:
    """Use instead of a fixed sleep, which races the transfer under load."""
    return await pump(lambda: None, predicate, timeout_s, interval_s)


async def pump(send, until, timeout_s: float = 15.0, interval_s: float = 0.02) -> bool:
    """State, actions and telemetry are lossy and a new subscriber misses
    the first samples, so a test streams until the other side has them."""
    loop = asyncio.get_running_loop()
    deadline = loop.time() + timeout_s
    while loop.time() < deadline:
        send()
        if until():
            return True
        await asyncio.sleep(interval_s)
    return bool(until())


def _make_token(
    identity: str,
    room: str,
    *,
    attributes: Optional[dict] = None,
    can_update_own_metadata: bool = True,
) -> str:
    # Lazy: livekit-api is only needed when integration tests run.
    from livekit import api

    grants = api.VideoGrants(
        room_join=True,
        room=room,
        can_publish=True,
        can_subscribe=True,
        can_update_own_metadata=can_update_own_metadata,
    )
    builder = (
        api.AccessToken(API_KEY, API_SECRET)
        .with_identity(identity)
        .with_grants(grants)
        .with_ttl(datetime.timedelta(hours=1))
    )
    if attributes:
        builder = builder.with_attributes(attributes)
    return builder.to_jwt()


class Pair:
    def __init__(self) -> None:
        self.room = new_room()
        self.schema: Any = BASIC
        self.robot_kwargs: dict = {}
        # Declares the robot's RPCs, before it connects.
        self.declare: Optional[Callable[[Robot], None]] = None
        self.operator_kwargs: dict = {}
        self.robot: Optional[Robot] = None
        self.operator: Optional[Operator] = None
        self.found = None
        self._peers: list = []

    def token(self, identity: str, **kwargs: Any) -> str:
        return _make_token(identity, self.room, **kwargs)

    async def start_robot(self, schema: Any = None, **kwargs: Any) -> Robot:
        if self.robot is not None:
            await self.robot.disconnect()
        robot = Robot(self.schema if schema is None else schema, **{**self.robot_kwargs, **kwargs})
        self._peers.append(robot)
        if self.declare is not None:
            self.declare(robot)
        await robot.connect(URL, self.token("robot"))
        self.robot = robot
        return robot

    async def add(self, peer: Any, identity: str, find: bool = True) -> Any:
        self._peers.append(peer)
        await peer.connect(URL, self.token(identity))
        if find:
            await peer.find_robot_participant()
        return peer

    async def start(self, claim: bool = True) -> None:
        await self.start_robot()
        self.operator = Operator(**self.operator_kwargs)
        await self.add(self.operator, "operator", find=False)
        self.found = await self.operator.find_robot_participant()
        if claim:
            await self.operator.set_active_operator("operator")
            assert await wait_for(lambda: self.robot.get_active_operator() == "operator")

    async def observer(self, identity: str = "observer", **kwargs: Any) -> Observer:
        return await self.add(Observer(**kwargs), identity)

    async def stop(self) -> None:
        for peer in reversed(self._peers):
            try:
                await peer.disconnect()
            except Exception:  # noqa: BLE001
                pass


@pytest.fixture
async def pair():
    p = Pair()
    try:
        yield p
    finally:
        await p.stop()


class RawPeer:
    def __init__(self, room: str, identity: str, attributes: Optional[dict] = None) -> None:
        from livekit import rtc

        self._token = _make_token(identity, room, attributes=attributes)
        self.room = rtc.Room()
        self.received: list[tuple[str, str, bytes]] = []
        self.room.on("data_received", self._on_data)

    def _on_data(self, packet) -> None:
        sender = packet.participant.identity if packet.participant else ""
        self.received.append((packet.topic, sender, bytes(packet.data)))

    def payloads(self, topic: str, sender: Optional[str] = None) -> list[bytes]:
        return [p for t, s, p in self.received if t == topic and sender in (None, s)]

    async def connect(self) -> None:
        await self.room.connect(URL, self._token)

    async def publish(self, topic: str, payload: bytes, *, reliable: bool = True) -> None:
        await self.room.local_participant.publish_data(payload, reliable=reliable, topic=topic)

    async def disconnect(self) -> None:
        await self.room.disconnect()
