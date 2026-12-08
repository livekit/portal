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

import pytest

from livekit.portal import Operator

from .conftest import group, identities, pump, schema, wait_for, FOREVER_MS

pytestmark = pytest.mark.asyncio

ROBOT = schema(
    [group("arm", {"j": "f32"}, rate=100)],
    [
        group("arm", {"a": "f32"}, rate=100, max_age_ms=FOREVER_MS),
        group("gripper", {"close": "bool"}, rate=100, max_age_ms=FOREVER_MS),
    ],
)


class Room:
    async def start(self, pair) -> "Room":
        pair.schema = ROBOT
        await pair.start()
        self.pair, self.active = pair, pair.operator
        self.shadow = await pair.add(Operator(), "shadow")
        self.listeners, self.heard = {}, {}
        for mode in ("none", "active", "all"):
            listener = await pair.observer(mode, action_subscription=mode)
            self.heard[mode] = []
            listener.on_action(lambda a, mode=mode: self.heard[mode].append((a.sender, a.active)))
            self.listeners[mode] = listener
        self.ran = []
        pair.robot.on_action(lambda a: self.ran.append((a.sender, a.active)))
        assert await wait_for(lambda: len(identities(self.listeners["all"].get_operator_participants())) == 2)
        return self

    def send(self) -> None:
        self.active.send_action({"a": 1.0}, group="arm")
        self.shadow.send_action({"a": 2.0}, group="arm")


async def test_each_mode_hears_its_share(pair):
    room = await Room().start(pair)
    heard = room.heard
    assert await pump(
        room.send,
        lambda: len(set(heard["all"])) == 2 and heard["active"] and room.ran,
    )
    await pump(room.send, lambda: False, timeout_s=0.3)

    assert heard["none"] == []
    assert set(heard["active"]) == {("operator", True)}
    assert set(heard["all"]) == {("operator", True), ("shadow", False)}
    assert set(room.ran) == {("operator", True)}

    listeners = room.listeners
    latest = listeners["active"].get_action("arm")
    assert (latest.sender, latest.active, latest.values) == ("operator", True, {"a": 1.0})
    assert listeners["active"].get_action() == {"arm": listeners["active"].get_action("arm")}
    assert listeners["active"].get_action("gripper") is None
    assert listeners["none"].get_action() == {}
    assert listeners["all"].get_action("arm") is not None

    assert listeners["none"].get_metrics().transport.actions_received == 0
    assert listeners["all"].get_metrics().transport.actions_received > 0
    assert room.active.get_action() == {} and room.shadow.get_action() == {}


async def test_a_handoff_shows_in_the_stream(pair):
    room = await Room().start(pair)
    heard = room.heard["all"]
    assert await pump(room.send, lambda: len(set(heard)) == 2)

    await room.listeners["all"].set_active_operator("shadow")
    assert await pump(room.send, lambda: ("shadow", True) in heard and ("operator", False) in heard)
    await pump(room.send, lambda: False, timeout_s=0.2)
    for sender in ("operator", "shadow"):
        flags = [active for s, active in heard if s == sender]
        assert flags.count(flags[0]) == flags.index(not flags[0]), f"{sender} flipped once"
    assert await pump(room.send, lambda: room.heard["active"][-1] == ("shadow", True))
    assert ("shadow", False) not in room.heard["active"]
    assert ("operator", False) not in room.heard["active"]


async def test_an_operator_hears_its_own_actions_as_others_would(pair):
    pair.schema = ROBOT
    await pair.start()
    own = {
        mode: await pair.add(Operator(action_subscription=mode), f"op-{mode}")
        for mode in ("none", "active", "all")
    }
    heard = {mode: [] for mode in own}
    for mode, op in own.items():
        op.on_action(lambda a, mode=mode: heard[mode].append((a.sender, a.active, a.values)))

    for op in own.values():
        op.send_action({"close": True}, group="gripper")
    await asyncio.sleep(0.3)
    assert heard["none"] == [] and heard["active"] == []
    assert heard["all"].count(("op-all", False, {"close": True})) == 1

    await own["active"].set_active_operator("op-active")
    assert await wait_for(lambda: own["active"].get_active_operator() == "op-active")
    own["active"].send_action({"close": False}, group="gripper")
    assert await wait_for(lambda: ("op-active", True, {"close": False}) in heard["active"])
    await asyncio.sleep(0.3)
    assert heard["active"].count(("op-active", True, {"close": False})) == 1
    assert own["active"].get_action("gripper").values == {"close": False}


async def test_an_echo_carries_what_went_on_the_wire(pair):
    pair.schema = schema(action=[group("io", {"led": "u8"}, rate=100)])
    pair.operator_kwargs = {"action_subscription": "all"}
    await pair.start()
    heard = []
    pair.operator.on_action(heard.append)
    now = pair.operator.get_time_us()
    pair.operator.send_action({"led": 300}, timestamp_us=now, in_reply_to_ts_us=now - 5)
    assert await wait_for(lambda: heard)
    echo = heard[0]
    assert (echo.values, echo.timestamp_us, echo.in_reply_to_ts_us) == ({"led": 255}, now, now - 5)
    assert (echo.group, echo.sender, echo.active) == ("io", "operator", True)

