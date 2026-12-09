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

"""Shared by the lerobot plugins, `lerobot-robot-livekit` and
`lerobot-teleoperator-livekit`."""
from __future__ import annotations

import asyncio
import threading
from typing import Any, Coroutine, TypeVar

T = TypeVar("T")


def split_observation_features(
    features: dict,
) -> tuple[list[str], dict[str, tuple[int, ...]]]:
    motor_keys: list[str] = []
    cameras: dict[str, tuple[int, ...]] = {}
    for key, val in features.items():
        if isinstance(val, tuple):
            cameras[key] = val
        else:
            motor_keys.append(key)
    return sorted(motor_keys), cameras


class BackgroundLoop:
    """An asyncio loop on its own thread, for lerobot's synchronous calls."""

    def __init__(self) -> None:
        self._loop = asyncio.new_event_loop()
        self._thread = threading.Thread(target=self._loop.run_forever, name="livekit-portal-loop", daemon=True)
        self._thread.start()

    def run(self, coro: Coroutine[Any, Any, T]) -> T:
        return asyncio.run_coroutine_threadsafe(coro, self._loop).result()

    def stop(self) -> None:
        self._loop.call_soon_threadsafe(self._loop.stop)
        self._thread.join(timeout=5.0)
        self._loop.close()
