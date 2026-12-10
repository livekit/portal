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

import ctypes
from typing import Union

import numpy as np

from . import livekit_portal_ffi as _ffi


class VideoFrameData:
    """One frame of a video. `data` is packed RGB24 (`W*H*3` bytes).

    A received frame's `data` is a read-only `memoryview` over Portal's own
    memory: no copy. It, and any array over it, keeps the frame's memory
    alive.
    """

    __slots__ = ("width", "height", "timestamp_us", "source", "data")

    def __init__(
        self,
        width: int,
        height: int,
        data: Union[bytes, bytearray, memoryview],
        timestamp_us: int,
        source: _ffi.Source = _ffi.Source.LIVE,
    ) -> None:
        self.width = width
        self.height = height
        self.timestamp_us = timestamp_us
        self.source = source
        self.data = data

    @classmethod
    def _wrap(cls, handle: _ffi.VideoFrame) -> "VideoFrameData":
        frame = cls.__new__(cls)
        frame.width = handle.width()
        frame.height = handle.height()
        frame.timestamp_us = handle.timestamp_us()
        frame.source = handle.source()
        frame.data = _rgb_view(handle)
        return frame

    def __repr__(self) -> str:
        return (
            f"VideoFrameData(width={self.width}, height={self.height}, "
            f"timestamp_us={self.timestamp_us}, source={self.source})"
        )


def _rgb_view(handle: _ffi.VideoFrame) -> memoryview:
    """A read-only view of the frame's RGB in Rust, which Rust keeps while
    `handle` lives and never writes. The view holds the handle: freed with
    the last view or array over it."""
    rgb = (ctypes.c_uint8 * handle.rgb_len()).from_address(handle.rgb_address())
    rgb._owner = handle  # type: ignore[attr-defined]
    return memoryview(rgb).cast("B").toreadonly()


def frame_bytes_to_numpy_rgb(data: Union[bytes, bytearray, memoryview], width: int, height: int) -> np.ndarray:
    """`VideoFrameData.data` as a `(H, W, 3)` uint8 RGB array.

    Zero-copy: the array views the input buffer. Over a received frame it is
    read-only; `.copy()` it for an array you can write.
    """
    expected = width * height * 3
    if len(data) != expected:
        raise ValueError(
            f"RGB frame size mismatch: expected {expected} bytes "
            f"(W*H*3 = {width}*{height}*3), got {len(data)}"
        )
    return np.frombuffer(data, dtype=np.uint8).reshape(height, width, 3)


def _array_bytes(frame: np.ndarray) -> Union[bytes, bytearray]:
    """The `bytes` or `bytearray` a uint8 array views whole and in order, as
    `np.frombuffer(buf)` makes: Portal reads it in place. Else a copy."""
    base = frame.base
    while isinstance(base, np.ndarray):
        base = base.base
    if isinstance(base, memoryview):
        base = base.obj
    if isinstance(base, (bytes, bytearray)) and frame.flags.c_contiguous and frame.nbytes == len(base):
        return base
    return frame.tobytes()
