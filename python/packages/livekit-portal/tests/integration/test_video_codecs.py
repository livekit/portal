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

import numpy as np
import pytest

from livekit.portal import PortalError, Source, frame_bytes_to_numpy_rgb

from .conftest import H, W, frame, pump, schema, video

pytestmark = pytest.mark.asyncio


async def _frames_flow(pair, **options) -> None:
    pair.schema = schema([], videos=[video("cam", **options)], views=[])
    await pair.start()
    frames = []
    pair.operator.on_video_frame("cam", lambda track, f: frames.append(f))
    send = lambda: pair.robot.send_video_frame("cam", frame(200))  # noqa: E731
    assert await pump(send, lambda: len(frames) >= 3, timeout_s=20), "no frames decoded"

    got = frames[-1]
    assert (got.width, got.height, got.source) == (W, H, Source.LIVE)
    pixels = frame_bytes_to_numpy_rgb(got.data, got.width, got.height)
    assert pixels.shape == (H, W, 3)
    # Lossy compression and a colour-space round trip: close, not equal.
    assert abs(float(pixels.mean()) - 200) < 12
    assert pair.found.get_schema().videos["cam"].codec == options.get("codec", "vp8")
    assert pair.operator.get_metrics().transport.frames_received["cam"] >= 3
    stamps = [f.timestamp_us for f in frames]
    assert stamps == sorted(stamps)


@pytest.mark.parametrize("codec", ["h264", "h265", "vp8", "vp9", "av1"])
async def test_frames_flow_for_each_codec(pair, codec):
    await _frames_flow(pair, codec=codec)


ENCODER_OPTIONS = {
    "bitrate": {"max_bitrate_kbps": 300},
    "simulcast": {"simulcast": True},
    "screencast": {"screencast": True},
}


async def test_encoder_options_publish_and_deliver(pair):
    pair.schema = schema(
        [], videos=[video(name, codec="h264", **o) for name, o in ENCODER_OPTIONS.items()], views=[]
    )
    await pair.start()
    frames = {name: [] for name in ENCODER_OPTIONS}
    for name in ENCODER_OPTIONS:
        pair.operator.on_video_frame(name, lambda track, f: frames[track].append(f))

    def send():
        for name in ENCODER_OPTIONS:
            pair.robot.send_video_frame(name, frame(200))

    assert await pump(send, lambda: all(len(f) >= 3 for f in frames.values()), timeout_s=30), {
        name: len(f) for name, f in frames.items()
    }
    for name, got in frames.items():
        assert (got[-1].width, got[-1].height, got[-1].source) == (W, H, Source.LIVE), name


async def test_frames_can_be_sent_as_raw_bytes(pair):
    pair.schema = schema([], videos=[video("cam")], views=[])
    await pair.start()
    data = frame(90).tobytes()
    send = lambda: pair.robot.send_video_frame("cam", data, width=W, height=H)  # noqa: E731
    assert await pump(send, lambda: pair.operator.get_video_frame("cam"), timeout_s=20)
    got = pair.operator.get_video_frame("cam")
    assert abs(float(np.frombuffer(got.data, dtype=np.uint8).mean()) - 90) < 12


async def test_a_frame_must_have_even_dimensions(pair):
    pair.schema = schema([], videos=[{"name": "cam", "codec": "vp8"}], views=[])
    await pair.start()
    with pytest.raises(PortalError.InvalidFrameDimensions):
        pair.robot.send_video_frame("cam", frame(width=63, height=48))
    with pytest.raises(PortalError.UnknownVideoTrack):
        pair.robot.send_video_frame("other", frame())
