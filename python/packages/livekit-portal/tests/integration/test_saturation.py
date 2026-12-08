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

"""A value that does not fit its declared dtype is clamped and reported."""
from __future__ import annotations

import pytest

from livekit.portal import DType

from .conftest import wait_for

pytestmark = pytest.mark.asyncio


async def test_out_of_range_action_is_clamped_with_one_warning(pair, capfd):
    for cfg in (pair.robot_cfg, pair.operator_cfg):
        cfg.add_action_typed([("mode", DType.I8), ("limit", DType.I8)])
    received = []
    await pair.start()
    pair.robot.on_action(lambda a: received.append(a.values))

    pair.operator.send_action({"mode": 9999, "limit": 127})
    pair.operator.send_action({"mode": 9999, "limit": 127})

    assert await wait_for(lambda: len(received) == 2)
    assert received[0] == {"mode": 127, "limit": 127}
    err = capfd.readouterr().err
    assert err.count("[saturated] stream 'action': field 'mode' clamped to I8 range") == 1
    assert "field 'limit'" not in err
