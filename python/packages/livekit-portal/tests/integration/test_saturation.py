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

from .conftest import group, pump, schema

pytestmark = pytest.mark.asyncio


async def test_out_of_range_action_is_clamped_with_one_warning(pair, capfd):
    pair.schema = schema(
        [{"name": "j", "dtype": "f32"}],
        [group("default", {"mode": "i8", "limit": "i8"}, rate=100)],
    )
    received = []
    await pair.start()
    pair.robot.on_action(lambda a: received.append(a.values))

    send = lambda: pair.operator.send_action({"mode": 9999, "limit": 127})  # noqa: E731
    assert await pump(send, lambda: len(received) >= 2)

    assert received[0] == {"mode": 127, "limit": 127}
    err = capfd.readouterr().err
    assert err.count("[saturated] group 'default': values out of range") == 1
    assert "clamped: mode\n" in err
