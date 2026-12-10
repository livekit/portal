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

"""Imports nothing from the package root, which imports this: the caller
passes in how to wrap each FFI record."""
from __future__ import annotations

import collections
import logging
import threading
import time
from dataclasses import dataclass, field
from typing import TYPE_CHECKING, Any, Callable, Deque, Dict, Mapping, Optional, Protocol, Tuple

if TYPE_CHECKING:
    from . import Action, Keypoint, PortalMetrics, State, TimeSyncSource, VideoFrameData
    from ._schema import RobotSchema

_log = logging.getLogger("livekit.portal.recording")

DEFAULT_MAX_QUEUED_FRAMES = 64
DEFAULT_METRICS_INTERVAL_S = 1.0


@dataclass(frozen=True)
class SessionInfo:
    """What a sink learns when a recording opens."""

    session: str
    identity: Optional[str]
    schema: "RobotSchema"
    raw_schema: str
    time_sync_source: "TimeSyncSource"
    started_at_us: int
    """`get_time_us()` when the recording opened, on the robot's clock."""
    get_time_us: Callable[[], int]


class Sink(Protocol):
    """Where an observer writes what it hears.

    Called from one writer thread, in the order heard: `open` first, `close`
    last. Optional methods: `write_frame_dropped(track, timestamp_us)` and
    `write_telemetry(telemetry)`.
    """

    def open(self, session: SessionInfo) -> None: ...
    def write_state(self, state: "State") -> None: ...
    def write_frame(self, track: str, frame: "VideoFrameData") -> None: ...
    def write_action(self, action: "Action") -> None: ...
    def write_keypoint(self, keypoint: "Keypoint") -> None: ...
    def write_metrics(self, metrics: "PortalMetrics") -> None: ...
    def close(self) -> None: ...


@dataclass
class ObserverMetrics:
    """Recording counters, surfaced as `Observer.get_metrics().observer`."""

    recording: bool = False
    frames_written: int = 0
    frames_dropped: int = 0
    """Frames dropped because the sink fell behind and the queue was full."""
    queued: int = 0


_Item = Tuple[str, Any]


@dataclass
class _Counters:
    frames_written: int = 0
    frames_dropped: int = 0
    queued_frames: int = 0
    failed_writes: Dict[str, int] = field(default_factory=dict)


class Recorder:
    """`enqueue` never blocks. A full queue drops video frames only: losing
    a keypoint would lose an episode boundary. `wrap` maps each record kind
    to what turns its FFI record into the one the sink takes."""

    def __init__(
        self,
        sink: Sink,
        wrap: Mapping[str, Callable[[Any], Any]],
        metrics: Callable[[], "PortalMetrics"],
        *,
        max_queued_frames: int = DEFAULT_MAX_QUEUED_FRAMES,
        metrics_interval_s: Optional[float] = DEFAULT_METRICS_INTERVAL_S,
    ) -> None:
        if max_queued_frames < 1:
            raise ValueError("max_queued_frames must be at least 1")
        self._sink = sink
        self._wrap = wrap
        self._metrics = metrics
        self._writers: Dict[str, Optional[Callable[..., None]]] = {
            "state": sink.write_state,
            "action": sink.write_action,
            "keypoint": sink.write_keypoint,
            "telemetry": getattr(sink, "write_telemetry", None),
            "frame": sink.write_frame,
            "frame_dropped": getattr(sink, "write_frame_dropped", None),
        }
        self._max_queued_frames = max_queued_frames
        self._metrics_interval_s = metrics_interval_s
        self._queue: Deque[_Item] = collections.deque()
        self._cond = threading.Condition()
        self._counters = _Counters()
        self._stopping = False
        self._thread: Optional[threading.Thread] = None

    def start(self, session: SessionInfo) -> None:
        self._sink.open(session)
        self._thread = threading.Thread(target=self._run, name="portal-recorder", daemon=True)
        self._thread.start()

    def enqueue(self, kind: str, item: Any) -> None:
        if kind == "telemetry" and self._writers["telemetry"] is None:
            return
        with self._cond:
            if self._stopping:
                return
            if kind == "frame":
                if self._counters.queued_frames >= self._max_queued_frames:
                    self._counters.frames_dropped += 1
                    if self._writers["frame_dropped"] is not None:
                        track, frame = item
                        self._queue.append(("frame_dropped", (track, frame.timestamp_us)))
                        self._cond.notify()
                    return
                self._counters.queued_frames += 1
            self._queue.append((kind, item))
            self._cond.notify()

    def stop(self) -> None:
        with self._cond:
            self._stopping = True
            self._cond.notify()
        if self._thread is not None:
            self._thread.join()

    def get_metrics(self) -> ObserverMetrics:
        with self._cond:
            return ObserverMetrics(
                recording=not self._stopping,
                frames_written=self._counters.frames_written,
                frames_dropped=self._counters.frames_dropped,
                queued=len(self._queue),
            )

    def _run(self) -> None:
        interval = self._metrics_interval_s
        next_metrics = time.monotonic() + interval if interval is not None else None
        while True:
            with self._cond:
                if not self._queue and not self._stopping:
                    timeout = None if next_metrics is None else max(0.0, next_metrics - time.monotonic())
                    self._cond.wait(timeout=timeout)
                batch = list(self._queue)
                self._queue.clear()
                self._counters.queued_frames = 0
                stopping = self._stopping
            for kind, item in batch:
                self._write(kind, item)
            if next_metrics is not None and (stopping or time.monotonic() >= next_metrics):
                self._write("metrics", None)
                next_metrics = time.monotonic() + interval
            if stopping:
                break
        try:
            self._sink.close()
        except Exception:  # noqa: BLE001
            _log.exception("recording sink raised in close()")

    def _write(self, kind: str, item: Any) -> None:
        try:
            if kind == "metrics":
                self._sink.write_metrics(self._metrics())
            elif kind in self._wrap:
                self._writers[kind](self._wrap[kind](item))
            else:
                self._writers[kind](*item)
                if kind == "frame":
                    self._counters.frames_written += 1
        except Exception:  # noqa: BLE001
            # A bad write loses one record, not the recording.
            failures = self._counters.failed_writes.get(kind, 0) + 1
            self._counters.failed_writes[kind] = failures
            if failures == 1:
                _log.exception("recording sink raised in write_%s(); recording continues", kind)
