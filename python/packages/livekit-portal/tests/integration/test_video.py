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

from livekit.portal import PortalError, Source, frame_bytes_to_numpy_rgb

from .conftest import H, W, frame, pump, schema, video


async def test_a_camera_frame_arrives_as_rgb(pair):
    pair.schema = schema([], videos=[video("cam")], views=[])
    await pair.start(claim=False)
    # First, before the camera's rate thins frames: a thinned frame is never checked.
    with pytest.raises(PortalError.InvalidFrameDimensions):
        pair.robot.send_video_frame("cam", frame(width=63, height=48))
    frames = []
    pair.operator.on_video_frame("cam", lambda track, f: frames.append((track, f)))
    send = lambda: pair.robot.send_video_frame("cam", frame(200))  # noqa: E731
    assert await pump(send, lambda: frames, timeout_s=20)
    track, got = frames[-1]
    assert (track, got.width, got.height, got.source) == ("cam", W, H, Source.LIVE)
    assert frame_bytes_to_numpy_rgb(got.data, got.width, got.height).shape == (H, W, 3)
    assert pair.operator.get_video_frame("cam").timestamp_us >= got.timestamp_us
