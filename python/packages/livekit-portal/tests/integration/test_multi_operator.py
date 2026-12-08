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

from livekit.portal import Operator, Robot

from .conftest import group, identities, pump, schema, wait_for, FOREVER_MS, URL

pytestmark = pytest.mark.asyncio

ROBOT = schema(
    [group("arm", {"j": "f32"}, rate=100)],
    [group("arm", {"a": "f32"}, rate=100, max_age_ms=FOREVER_MS)],
)


async def _room(pair, *names: str):
    pair.schema = ROBOT
    await pair.start(claim=False)
    ran = []
    pair.robot.on_action(lambda a: ran.append((a.sender, a.values["a"])))
    extra = [await pair.add(Operator(), name) for name in names]
    assert await wait_for(lambda: len(identities(pair.robot.get_operator_participants())) == 1 + len(names))
    return extra, ran


async def _everyone_sees(peers, identity) -> bool:
    return await wait_for(lambda: all(p.get_active_operator() == identity for p in peers))


async def test_without_an_active_operator_every_action_is_dropped(pair):
    _, ran = await _room(pair)
    assert pair.robot.get_active_operator() is None and pair.operator.get_active_operator() is None
    await pump(lambda: pair.operator.send_action({"a": 1.0}), lambda: ran, timeout_s=0.5)
    assert ran == [] and pair.robot.get_action() == {}
    assert pair.operator.get_metrics().transport.actions_sent > 0


async def test_handoff_moves_whose_actions_run(pair):
    (b,), ran = await _room(pair, "op-b")
    a = pair.operator
    await a.set_active_operator("operator")
    assert await _everyone_sees([pair.robot, a, b], "operator")

    def both():
        a.send_action({"a": 1.0})
        b.send_action({"a": 2.0})

    assert await pump(both, lambda: len(ran) >= 5)
    assert {sender for sender, _ in ran} == {"operator"}

    await b.set_active_operator("op-b")
    assert await _everyone_sees([pair.robot, a, b], "op-b")
    assert await pump(both, lambda: ran[-1] == ("op-b", 2.0))
    await asyncio.sleep(0.2)
    ran.clear()
    assert await pump(both, lambda: len(ran) >= 5)
    assert set(ran) == {("op-b", 2.0)}
    assert pair.robot.get_action()["arm"].sender == "op-b"


@pytest.mark.parametrize("who", ["operator", "other-operator", "observer", "robot"])
async def test_anyone_with_a_role_can_move_the_pointer(pair, who):
    (b,), ran = await _room(pair, "op-b")
    observer = await pair.observer()
    mover = {
        "operator": b, "other-operator": pair.operator, "observer": observer, "robot": pair.robot,
    }[who]
    everyone = [pair.robot, pair.operator, b, observer]

    await mover.set_active_operator("op-b")
    assert await _everyone_sees(everyone, "op-b")
    assert await pump(lambda: b.send_action({"a": 3.0}), lambda: ran)
    assert ran[0] == ("op-b", 3.0)

    await mover.set_active_operator(None)
    assert await _everyone_sees(everyone, None)
    await asyncio.sleep(0.2)
    ran.clear()
    await pump(lambda: b.send_action({"a": 4.0}), lambda: ran, timeout_s=0.5)
    assert ran == []


async def test_the_change_is_announced_to_every_peer(pair):
    await _room(pair)
    observer = await pair.observer()
    heard = {"robot": [], "operator": [], "observer": []}
    for name, peer in (("robot", pair.robot), ("operator", pair.operator), ("observer", observer)):
        peer.on_active_operator_changed(heard[name].append)

    await observer.set_active_operator("operator")
    await pair.robot.set_active_operator(None)
    assert await wait_for(lambda: all(h == ["operator", None] for h in heard.values())), heard
    await pair.robot.set_active_operator(None)
    await asyncio.sleep(0.3)
    assert all(h == ["operator", None] for h in heard.values()), heard


async def test_a_token_can_seed_the_active_operator(pair):
    robot = Robot(ROBOT)
    pair._peers.append(robot)
    ran = []
    robot.on_action(lambda a: ran.append(a.sender))
    seeded = pair.token("robot", attributes={"lk.portal.active_operator": "operator"})
    await robot.connect(URL, seeded)
    assert robot.get_active_operator() == "operator"

    op = await pair.add(Operator(), "operator")
    assert await wait_for(lambda: op.get_active_operator() == "operator")
    assert await pump(lambda: op.send_action({"a": 1.0}), lambda: ran)


async def test_the_pointer_survives_its_operator_leaving(pair):
    _, ran = await _room(pair)
    await pair.operator.set_active_operator("operator")
    left, joined = [], []
    pair.robot.on_operator_left(left.append)
    pair.robot.on_operator_joined(joined.append)

    await pair.operator.disconnect()
    assert await wait_for(lambda: left == ["operator"])
    assert pair.robot.get_active_operator() == "operator" and identities(pair.robot.get_operator_participants()) == []

    back = await pair.add(Operator(), "operator")
    assert await wait_for(lambda: joined == ["operator"])
    assert back.get_active_operator() == "operator"
    assert await pump(lambda: back.send_action({"a": 7.0}), lambda: ran)
    assert ran[-1] == ("operator", 7.0)


async def test_the_robots_last_action_goes_when_its_sender_leaves(pair):
    _, ran = await _room(pair)
    await pair.operator.set_active_operator("operator")
    assert await pump(lambda: pair.operator.send_action({"a": 1.0}), lambda: pair.robot.get_action())
    await pair.operator.disconnect()
    assert await wait_for(lambda: pair.robot.get_action() == {})


async def test_the_robots_last_action_goes_when_control_is_taken_away(pair):
    (b,), ran = await _room(pair, "op-b")
    await pair.operator.set_active_operator("operator")
    assert await pump(lambda: pair.operator.send_action({"a": 1.0}), lambda: pair.robot.get_action())
    await b.set_active_operator("op-b")
    assert pair.robot.get_active_operator() == "op-b"
    assert pair.robot.get_action() == {}


async def test_rosters_list_operators_and_observers_apart(pair):
    (b,), _ = await _room(pair, "op-b")
    observer = await pair.observer()
    for peer in (pair.robot, pair.operator, b, observer):
        own = peer.identity
        assert await wait_for(
            lambda: set(identities(peer.get_operator_participants())) == {"operator", "op-b"} - {own}
            and identities(peer.get_observer_participants()) == [o for o in ["observer"] if o != own]
        ), own

    await observer.disconnect()
    await b.disconnect()
    assert await wait_for(
        lambda: identities(pair.robot.get_operator_participants()) == ["operator"] and identities(pair.robot.get_observer_participants()) == []
    )


async def test_the_robots_own_call_returns_with_the_change_made(pair):
    await pair.start(claim=False)
    await pair.robot.set_active_operator("operator")
    assert pair.robot.get_active_operator() == "operator"
    await pair.robot.set_active_operator(None)
    assert pair.robot.get_active_operator() is None
