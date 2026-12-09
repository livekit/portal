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

from livekit.portal import PortalError, Source, View

from .conftest import H, W, frame, group, pump, schema, video


ROBOT = schema(
    [group("arm", {"j1": "f32"}, rate=50), group("base", {"vx": "f64"}, rate=50)],
    videos=[video("front", rate=30)],
    views=[{"name": "policy", "rate": 10, "include": ["arm", "base", "front"]}],
)


async def test_a_view_observes_its_groups_and_cameras(pair):
    pair.schema = ROBOT
    await pair.start(claim=False)
    op, robot = pair.operator, pair.robot
    assert pair.found.get_raw_schema() == robot.get_raw_schema()
    assert pair.found.get_schema() == robot.get_schema()
    op.add_view("mine", rate=5, include=["base"])
    assert op.get_views() == [
        View("policy", 10.0, ["arm", "base", "front"]),
        View("mine", 5.0, ["base"]),
    ]
    with pytest.raises(PortalError.InvalidView, match="'leg' is neither a state group nor a camera"):
        op.add_view("bad", rate=5, include=["leg"])
    policy = []
    op.on_observation(policy.append, view="policy")

    def send():
        robot.send_state({"j1": 1.0, "vx": 2.0})
        robot.send_video_frame("front", frame())

    assert await pump(send, lambda: policy and op.get_observation("mine"))
    obs = policy[-1]
    assert (obs.view, obs.state) == ("policy", {"j1": 1.0, "vx": 2.0})
    arm = obs.groups["arm"]
    assert arm.source == Source.LIVE and arm.timestamp_us == obs.timestamp_us
    front = obs.frames["front"]
    assert (front.width, front.height, front.source) == (W, H, Source.LIVE)
    assert front.timestamp_us <= obs.timestamp_us
    assert op.get_observation("mine").state == {"vx": 2.0}
