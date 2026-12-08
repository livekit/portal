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

from .conftest import FOREVER_MS, group, pump, schema, wait_for

pytestmark = pytest.mark.asyncio

MAX_AGE_MS = 300
ROBOT = schema(
    [group("arm", {"j": "f32"}, rate=50)],
    [
        group("arm", {"a": "f32"}, rate=50, max_age_ms=MAX_AGE_MS),
        group("gripper", {"close": "bool"}, rate=50, max_age_ms=FOREVER_MS),
        group("base", {"vx": "f32"}, rate=10),
    ],
)
COMMAND = {"a": 1.0, "close": True, "vx": 0.5}


async def test_an_action_expires_after_max_age(pair):
    pair.schema = ROBOT
    await pair.start()
    send = lambda: pair.operator.send_action(COMMAND)  # noqa: E731
    assert await pump(send, lambda: len(pair.robot.get_action()) == 3)
    await pump(send, lambda: False, timeout_s=2 * MAX_AGE_MS / 1000)
    assert "arm" in pair.robot.get_action()

    loop = asyncio.get_running_loop()
    stopped = loop.time()
    assert await wait_for(lambda: "arm" not in pair.robot.get_action(), interval_s=0.01)
    assert 0.5 * MAX_AGE_MS / 1000 <= loop.time() - stopped <= MAX_AGE_MS / 1000 + 0.2

    assert await wait_for(lambda: set(pair.robot.get_action()) == {"gripper"})
    await asyncio.sleep(0.5)
    assert pair.robot.get_action()["gripper"].values == {"close": True}

    assert await pump(send, lambda: len(pair.robot.get_action()) == 3)


async def test_an_action_already_too_old_on_arrival_is_not_run(pair):
    pair.schema = ROBOT
    await pair.start()
    ran = []
    pair.robot.on_action(ran.append)
    stale = lambda: pair.operator.send_action(  # noqa: E731
        {"a": 1.0}, group="arm", timestamp_us=pair.operator.get_time_us() - 2 * MAX_AGE_MS * 1000
    )
    dropped = lambda: pair.robot.get_metrics().transport.actions_dropped_stale  # noqa: E731
    assert await pump(stale, dropped, interval_s=0.05)
    assert ran == [] and pair.robot.get_action() == {}


async def test_the_operator_side_keeps_no_deadman(pair):
    pair.schema = ROBOT
    pair.operator_kwargs = {"action_subscription": "active"}
    await pair.start()
    send = lambda: pair.operator.send_action({"a": 1.0}, group="arm")  # noqa: E731
    assert await pump(send, lambda: pair.robot.get_action())
    assert await wait_for(lambda: pair.robot.get_action() == {})
    assert pair.operator.get_action("arm").values == {"a": 1.0}
