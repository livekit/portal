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


def frame_bytes_to_numpy_rgb(data: bytes, width: int, height: int) -> np.ndarray:
    """`VideoFrameData.data` as a `(H, W, 3)` uint8 RGB array.

    Zero-copy: the array views the input bytes. Copy before mutating.
    """
    expected = width * height * 3
    if len(data) != expected:
        raise ValueError(
            f"RGB frame size mismatch: expected {expected} bytes "
            f"(W*H*3 = {width}*{height}*3), got {len(data)}"
        )
    return np.frombuffer(data, dtype=np.uint8).reshape(height, width, 3)
