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

from livekit.portal import PortalError

from .conftest import BASIC, pump, schema, wait_for

pytestmark = pytest.mark.asyncio

SAMPLE = {"power/battery_v": 24.5, "estop": True, "errors": 3}

ROBOT = schema(
    [{"name": "j", "dtype": "f32"}],
    telemetry=[
        {"name": "power/battery_v", "dtype": "f32"},
        {"name": "estop", "dtype": "bool"},
        {"name": "errors", "dtype": "u16"},
    ],
)


async def test_robot_telemetry_reaches_the_operator(pair):
    pair.schema = ROBOT
    await pair.start()
    heard = []
    pair.operator.on_telemetry(heard.append)
    assert await pump(lambda: pair.robot.send_telemetry(SAMPLE), lambda: heard)
    t = heard[0]
    assert (t.sender, t.values) == ("robot", SAMPLE)
    assert t.values["estop"] is True and type(t.values["errors"]) is int
    assert abs(pair.robot.get_time_us() - t.timestamp_us) < 2_000_000
    assert pair.operator.get_telemetry("robot").sender == "robot"
    assert pair.operator.get_telemetry("nobody") is None
    assert pair.operator.get_observation() is None
    assert pair.operator.get_metrics().transport.telemetry_received >= 1
    assert pair.robot.get_metrics().transport.telemetry_sent >= 1

    stamp = pair.robot.get_time_us() + 1_000_000
    stamped = lambda: pair.robot.send_telemetry(SAMPLE, timestamp_us=stamp)  # noqa: E731
    assert await pump(stamped, lambda: heard[-1].timestamp_us == stamp)


async def test_unsent_fields_carry_forward(pair):
    pair.schema = ROBOT
    await pair.start()
    heard = []
    pair.operator.on_telemetry(heard.append)
    assert await pump(lambda: pair.robot.send_telemetry(SAMPLE), lambda: heard)

    battery = lambda: pair.robot.send_telemetry({"power/battery_v": 12.0})  # noqa: E731
    assert await pump(battery, lambda: heard[-1].values["power/battery_v"] == 12.0)
    assert heard[-1].values == {**SAMPLE, "power/battery_v": 12.0}


async def test_every_role_can_send_and_is_told_apart_by_sender(pair):
    pair.schema = ROBOT
    await pair.start()
    observer = await pair.observer()
    heard = []
    pair.robot.on_telemetry(heard.append)

    def send():
        pair.operator.send_telemetry({**SAMPLE, "power/battery_v": 1.0})
        observer.send_telemetry({**SAMPLE, "power/battery_v": 2.0})

    assert await pump(send, lambda: {t.sender for t in heard} == {"operator", "observer"})
    assert pair.robot.get_telemetry("observer").values["power/battery_v"] == 2.0
    assert pair.robot.get_telemetry("operator").values["power/battery_v"] == 1.0
    assert pair.robot.get_telemetry("robot") is None


async def test_bad_telemetry_raises(pair):
    pair.schema = ROBOT
    await pair.start()
    for peer in (pair.robot, pair.operator):
        with pytest.raises(PortalError.UnknownField, match="unknown field: volts"):
            peer.send_telemetry({"volts": 1.0})
        with pytest.raises(PortalError.DtypeMismatch, match="'estop' is declared bool"):
            peer.send_telemetry({"estop": 1})
    assert pair.robot.get_metrics().transport.telemetry_sent == 0


async def test_telemetry_needs_a_telemetry_section(pair):
    pair.schema = BASIC
    await pair.start()
    for peer in (pair.robot, pair.operator):
        with pytest.raises(PortalError.NoTelemetrySchema):
            peer.send_telemetry({"power/battery_v": 1.0})
    assert await wait_for(lambda: pair.operator.get_telemetry("robot") is None)
