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

from .conftest import pump, schema


SAMPLE = {"power/battery_v": 24.5, "estop": True, "errors": 3}
ROBOT = schema(
    [{"name": "j", "dtype": "f32"}],
    telemetry=[
        {"name": "power/battery_v", "dtype": "f32"},
        {"name": "estop", "dtype": "bool"},
        {"name": "errors", "dtype": "u16"},
    ],
)


async def test_telemetry_reaches_another_peer_typed(pair):
    pair.schema = ROBOT
    await pair.start(claim=False)
    heard = []
    pair.operator.on_telemetry(heard.append)
    assert await pump(lambda: pair.robot.send_telemetry(SAMPLE, timestamp_us=1234), lambda: heard)
    t = heard[0]
    assert (t.sender, t.values, t.timestamp_us) == ("robot", SAMPLE, 1234)
    assert t.values["estop"] is True and type(t.values["errors"]) is int
    assert pair.operator.get_telemetry("robot") == heard[-1]
