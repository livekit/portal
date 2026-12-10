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

from livekit.portal import Observer, PortalError, Source

from .conftest import H, W, frame, group, pump, schema, video


KEY_A = b"a" * 32
KEY_B = b"b" * 32
ROBOT = schema(
    [group("arm", {"j": "f32"}, rate=50)],
    [group("arm", {"a": "f32"}, rate=50)],
    videos=[video("cam")],
)


async def test_only_a_peer_with_the_robots_key_can_use_it(pair):
    pair.schema = ROBOT
    pair.robot_kwargs = pair.operator_kwargs = {"e2ee_key": KEY_A}
    await pair.start()
    stranger = await pair.add(Observer(e2ee_key=KEY_B), "stranger", find=False)

    def robot_side():
        pair.robot.send_state({"j": 0.5})
        pair.robot.send_video_frame("cam", frame(200))

    assert await pump(robot_side, pair.operator.get_observation)
    obs = pair.operator.get_observation()
    cam = obs.frames["cam"]
    assert obs.state == {"j": 0.5} and (cam.width, cam.height, cam.source) == (W, H, Source.LIVE)
    assert await pump(lambda: pair.operator.send_action({"a": 1.5}), lambda: pair.robot.get_action("arm"))
    # Which of the two it is depends on which timeout fires first.
    with pytest.raises((PortalError.TimeSyncTimeout, PortalError.NoRobot)):
        await stranger.find_robot_participant(timeout=1.5)
    assert not stranger.is_time_synced()
