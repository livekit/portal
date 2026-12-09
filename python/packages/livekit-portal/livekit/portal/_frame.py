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

import gc
from typing import Optional, Union

import numpy as np

from . import livekit_portal_ffi as _ffi


class VideoFrameData:
    """One frame of a video. `data` is packed RGB24 (`W*H*3` bytes).

    A received frame holds Portal's decoded pixels, and converts them into a
    `bytearray` the first time `data` is read: a frame nobody reads costs no
    conversion and no copy.
    """

    __slots__ = ("width", "height", "timestamp_us", "source", "_data", "_handle")

    def __init__(
        self,
        width: int,
        height: int,
        data: Union[bytes, bytearray],
        timestamp_us: int,
        source: _ffi.Source = _ffi.Source.LIVE,
    ) -> None:
        self.width = width
        self.height = height
        self.timestamp_us = timestamp_us
        self.source = source
        self._data: Optional[Union[bytes, bytearray]] = data
        self._handle: Optional[_ffi.VideoFrame] = None

    @classmethod
    def _wrap(cls, handle: _ffi.VideoFrame) -> "VideoFrameData":
        frame = cls.__new__(cls)
        frame.width = handle.width()
        frame.height = handle.height()
        frame.timestamp_us = handle.timestamp_us()
        frame.source = handle.source()
        frame._data = None
        frame._handle = handle
        return frame

    @property
    def data(self) -> Union[bytes, bytearray]:
        """Packed RGB24. For a received frame, a `bytearray` read on first
        access and kept; `np.frombuffer` views it without a copy."""
        # The handle is let go only after `_data` is set, so a reader on
        # another thread finds one or the other.
        handle = self._handle
        data = self._data
        if data is not None:
            return data
        assert handle is not None
        data = bytearray(self.width * self.height * 3)
        handle.read_rgb(data)
        # UniFFI lends the bytearray through a ctypes reference cycle that pins
        # it until a collection; the youngest generation frees it (~20 us).
        gc.collect(0)
        self._data = data
        self._handle = None
        return data

    def __repr__(self) -> str:
        return (
            f"VideoFrameData(width={self.width}, height={self.height}, "
            f"timestamp_us={self.timestamp_us}, source={self.source})"
        )


def frame_bytes_to_numpy_rgb(data: Union[bytes, bytearray], width: int, height: int) -> np.ndarray:
    """`VideoFrameData.data` as a `(H, W, 3)` uint8 RGB array.

    Zero-copy: the array views the input buffer. Over a received frame's
    `bytearray` it is writable and shares its memory: copy before mutating
    if the frame is read elsewhere too.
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
