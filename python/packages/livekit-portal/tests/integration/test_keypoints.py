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

from livekit.portal import Keypoint, PortalError, Role

from .conftest import identities, wait_for


async def test_a_keypoint_reaches_every_role_with_its_payload(pair):
    await pair.start(claim=False)
    observer = await pair.observer()
    heard = {"robot": [], "observer": []}
    pair.robot.on_keypoint(heard["robot"].append)
    observer.on_keypoint(heard["observer"].append)
    assert await wait_for(
        lambda: identities(pair.operator.get_participants(), Role.OBSERVER) == ["observer"]
    )

    payload = {"text": "ünïcödé 🤖", "nested": {"xs": [1, 2.5, None], "ok": True}}
    assert await pair.operator.send_keypoint("note", payload, timestamp_us=1234) == ["observer"]
    assert await wait_for(lambda: all(heard.values()))
    expected = [Keypoint("note", payload, 1234, "operator")]
    assert heard == {"robot": expected, "observer": expected}
    with pytest.raises(PortalError.Room, match="exceeds the negotiated maximum message size"):
        await pair.operator.send_keypoint("blob", {"data": "x" * 200_000})
