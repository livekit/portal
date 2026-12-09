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

from .conftest import URL, group, pump, schema

pytest.importorskip("lerobot_robot_livekit", reason="needs lerobot-robot-livekit")
from lerobot_robot_livekit import LiveKitRobot, LiveKitRobotConfig  # noqa: E402

ROBOT = schema(
    [group("arm", {"j": "f32"}), group("base", {"vx": "f32"})],
    [group("arm", {"a": "f32"})],
    views=[{"name": "arm_only", "rate": 30, "include": ["arm"]}],
)


async def test_the_plugin_declares_what_its_view_observes(pair):
    pair.schema = ROBOT
    await pair.start_robot()
    plugin = LiveKitRobot(LiveKitRobotConfig(url=URL, token=pair.token("lerobot"), view="arm_only"))
    await asyncio.to_thread(plugin.connect)
    try:
        assert plugin.observation_features == {"j": float}
        assert plugin.action_features == {"a": float}
        assert await pump(lambda: pair.robot.send_state({"j": 0.5, "vx": 1.0}), plugin.get_observation)
        assert plugin.get_observation().keys() == plugin.observation_features.keys()
    finally:
        await asyncio.to_thread(plugin.disconnect)
