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

from livekit.portal import Observer, Operator, PortalError, Source

from .conftest import H, W, frame, group, pump, schema, video, wait_for


KEY_A = b"a" * 32
KEY_B = b"b" * 32
ROBOT = schema(
    [group("arm", {"j": "f32"}, rate=50)],
    [group("arm", {"a": "f32"}, rate=50)],
    telemetry=[{"name": "battery", "dtype": "f32"}],
    videos=[video("cam")],
)


def _home(robot) -> None:
    @robot.rpc
    def home(word: str) -> str:
        return f"home:{word}"


async def test_with_the_same_key_everything_flows(pair):
    pair.schema = ROBOT
    pair.declare = _home
    pair.robot_kwargs = pair.operator_kwargs = {"e2ee_key": KEY_A}
    await pair.start()
    observer = await pair.add(Observer(e2ee_key=KEY_A, action_subscription="all"), "observer")
    keypoints, telemetry = [], []
    observer.on_keypoint(keypoints.append)
    observer.on_telemetry(telemetry.append)

    def robot_side():
        pair.robot.send_state({"j": 0.5})
        pair.robot.send_video_frame("cam", frame(200))
        pair.robot.send_telemetry({"battery": 0.9})

    for peer in (pair.operator, observer):
        assert await pump(robot_side, peer.get_observation), peer.role
        obs = peer.get_observation()
        assert obs.state == {"j": 0.5}
        cam = obs.frames["cam"]
        assert (cam.width, cam.height, cam.source) == (W, H, Source.LIVE)
    assert await wait_for(lambda: telemetry)

    assert await pump(lambda: pair.operator.send_action({"a": 1.5}), pair.robot.get_action)
    assert pair.robot.get_action()["arm"].values == {"a": 1.5}
    assert await pump(lambda: pair.operator.send_action({"a": 1.5}), lambda: observer.get_action("arm"))

    assert await pair.operator.send_keypoint("mark", {"n": 1}) == ["observer"]
    assert await wait_for(lambda: keypoints)
    assert (keypoints[0].type, keypoints[0].payload) == ("mark", {"n": 1})
    assert await pair.found.call("home", word="now") == "home:now"


@pytest.mark.parametrize(
    "robot_key, peer_key",
    [(KEY_A, KEY_B), (KEY_A, None), (None, KEY_A)],
    ids=["mismatched", "only-robot", "only-peer"],
)
@pytest.mark.parametrize("role", [Operator, Observer])
async def test_without_the_same_key_the_robot_cannot_be_used(pair, role, robot_key, peer_key):
    pair.schema = ROBOT
    await pair.start_robot(e2ee_key=robot_key)
    peer = await pair.add(role(e2ee_key=peer_key), "peer", find=False)
    # Which of the two it is depends on which timeout fires first.
    with pytest.raises((PortalError.TimeSyncTimeout, PortalError.NoRobot)):
        await peer.find_robot_participant(timeout=1.5)
    assert not peer.is_time_synced()
    assert peer.get_observation() is None
