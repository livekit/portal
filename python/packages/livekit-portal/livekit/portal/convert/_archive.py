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

import bisect
import io
import json
import logging
import os
from dataclasses import dataclass, field
from pathlib import Path
from typing import Any, Dict, Iterator, List, Optional, Tuple

import numpy as np

from .. import Keypoint
from .._schema import RobotSchema, View

logger = logging.getLogger(__name__)

_RGB = 2  # rerun.datatypes.ColorModel.RGB


@dataclass(frozen=True)
class Schema:
    """What a row of the archive holds, in field order: the state groups and
    cameras of the view it is read as, and every action field."""

    session: str
    state: List[str]
    action: List[str]
    cameras: List[str]
    view: str
    fps: float
    """Rows per second: the view's rate, or its tick stream's if that is lower."""


@dataclass(frozen=True)
class Episode:
    """A span of `robot_time`, inclusive at both ends."""

    task: str
    start_us: int
    end_us: int


@dataclass(frozen=True)
class EpisodeRule:
    """How keypoints cut a session into episodes.

    A second `start` closes the open episode first. `discard` closes it and
    drops it. An episode still open at the end is dropped. An archive with no
    `start` keypoint is one episode.
    """

    start: str = "recording"
    end: str = "idle"
    discard: str = "discard"
    default_task: str = ""


@dataclass(frozen=True)
class Selection:
    """Whose actions go into the rows, and how stale a sample may be.

    `sender=None` takes the active actions; a name takes that sender's,
    active or not. `max_stale_us=None` bounds each stream by its own
    `max_age_ms`.
    """

    sender: Optional[str] = None
    max_stale_us: Optional[int] = None


@dataclass(frozen=True)
class Row:
    timestamp_us: int
    """The observation's `robot_time`: the tick stream's sample. The state,
    frames and action are as of here."""
    action_timestamp_us: int
    """When the action was sent; the latest, with several action groups."""
    sender: str
    active: bool
    state: Dict[str, float]
    action: Dict[str, float]
    frames: Dict[str, np.ndarray]
    """`(H, W, 3)` uint8 RGB per camera."""


@dataclass
class _Action:
    sender: str
    robot_us: int
    action_us: int
    active: bool = False
    values: Dict[str, float] = field(default_factory=dict)


class _Frames:
    """Frames stay in their arrow columns and are decoded one at a time:
    copying every blob up front would hold the video several times over."""

    def __init__(self) -> None:
        self._index: List[Tuple[int, int, int]] = []  # (ts_us, batch, row)
        self._batches: List[Any] = []

    def add(self, times: List[int], batch) -> None:
        number = len(self._batches)
        self._batches.append(batch)
        self._index.extend((ts, number, row) for row, ts in enumerate(times) if ts is not None)

    def finish(self) -> None:
        self._index.sort()

    def times(self) -> List[int]:
        return [ts for ts, _, _ in self._index]

    def at(self, ts_us: int, max_stale_us: int) -> Optional[np.ndarray]:
        i = bisect.bisect_right(self._index, (ts_us, float("inf"), 0)) - 1
        return None if i < 0 or ts_us - self._index[i][0] > max_stale_us else self._decode(i)

    def first(self) -> Optional[np.ndarray]:
        return self._decode(0) if self._index else None

    def _decode(self, i: int) -> np.ndarray:
        _, number, row = self._index[i]
        return _decode(self._batches[number], row)


class Archive:
    """One `.rrd` written by `RrdSink`, read back as one view."""

    def __init__(self, path: Path, schema: Schema, robot: RobotSchema, view: View) -> None:
        self.path = path
        self.schema = schema
        self.keypoints: List[Keypoint] = []
        self._robot = robot
        self._view = view
        # Ascending: state by timestamp, actions by (answered, sent).
        self._states: Dict[str, List[Tuple[int, Dict[str, float]]]] = {g: [] for g in robot.state}
        self._actions: Dict[str, List[_Action]] = {g: [] for g in robot.action}
        self._frames: Dict[str, _Frames] = {camera: _Frames() for camera in schema.cameras}

    @property
    def senders(self) -> List[str]:
        return sorted({a.sender for actions in self._actions.values() for a in actions})

    def frame_shape(self, camera: str) -> Optional[Tuple[int, int, int]]:
        frame = self._frames[camera].first()
        return None if frame is None else frame.shape

    def episodes(self, rule: EpisodeRule) -> List[Episode]:
        marks = sorted(self.keypoints, key=lambda kp: kp.timestamp_us)
        if not any(kp.type == rule.start for kp in marks):
            times = [ts for series in self._states.values() for ts, _ in series]
            times += [a.robot_us for series in self._actions.values() for a in series]
            return [Episode(rule.default_task, min(times), max(times))] if times else []

        episodes: List[Episode] = []
        open_at: Optional[Keypoint] = None
        for kp in marks:
            if kp.type not in (rule.start, rule.end, rule.discard):
                continue
            if open_at is not None and kp.type != rule.discard:
                payload = open_at.payload
                task = payload.get("task_description", payload.get("task"))
                task = rule.default_task if task is None else str(task)
                episodes.append(Episode(task, open_at.timestamp_us, kp.timestamp_us))
            open_at = kp if kp.type == rule.start else None
        if open_at is not None:
            logger.warning("%s: an episode opened at %d never closed; dropped", self.path.name, open_at.timestamp_us)
        return episodes

    def rows(self, episode: Episode, selection: Selection) -> Iterator[Row]:
        """One row per observation of the view inside `episode`.

        The tick stream times the rows, thinned to the view's rate. Every
        other stream, actions included, gives its newest sample at or before
        the row; a row with one missing or too old is skipped.
        """
        view = self._view
        groups = [name for name in view.include if name in self._states]

        def stale(stream) -> int:
            if selection.max_stale_us is not None:
                return selection.max_stale_us
            return int(stream.max_age_ms * 1000)

        actions = {
            group: [a for a in series
                    if (a.active if selection.sender is None else a.sender == selection.sender)]
            for group, series in self._actions.items()
        }
        min_gap_us = int(1_000_000 / view.rate) * 4 // 5
        last_us: Optional[int] = None
        tick = _tick(view, self._robot)
        ticks = (
            [ts for ts, _ in self._states[tick]] if tick in self._states
            else self._frames[tick].times()
        )
        for tick_us in ticks:
            if not episode.start_us <= tick_us <= episode.end_us:
                continue
            if last_us is not None and tick_us < last_us + min_gap_us:
                continue
            last_us = tick_us

            state: Dict[str, float] = {}
            for group in groups:
                sample = _as_of(
                    self._states[group], tick_us, stale(self._robot.state[group]), lambda s: s[0]
                )
                if sample is None:
                    break
                state.update(sample[1])
            else:
                # Of several actions answering the same timestamp, the last sent.
                picked = [
                    _as_of(series, tick_us, stale(self._robot.action[group]), lambda a: a.robot_us)
                    for group, series in actions.items()
                ]
                if any(action is None for action in picked):
                    continue
                frames = {}
                for camera, column in self._frames.items():
                    frame = column.at(tick_us, stale(self._robot.videos[camera]))
                    if frame is None:
                        break
                    frames[camera] = frame
                else:
                    values = {name: v for action in picked for name, v in action.values.items()}
                    latest = max(picked, key=lambda a: a.action_us, default=None)
                    yield Row(
                        timestamp_us=tick_us,
                        action_timestamp_us=tick_us if latest is None else latest.action_us,
                        sender="" if latest is None else latest.sender,
                        active=latest is not None and latest.active,
                        state=state,
                        action={name: values[name] for name in self.schema.action},
                        frames=frames,
                    )


def _tick(view: View, robot: RobotSchema) -> str:
    if view.tick is not None:
        return view.tick
    return next((name for name in view.include if name in robot.state), view.include[0])


def read_archive(path: "str | os.PathLike[str]", view: Optional[str] = None) -> Archive:
    """Parse one `.rrd`, to be read as `view`: one of the robot's views (its
    first by default), or a state group or camera, for every stream ticked by
    that one.

    Field order comes from the archive's `portal/schema`: Rerun entities are
    unordered, and guessing would permute the joints."""
    try:
        from rerun.chunk import RrdReader
    except ImportError as e:  # pragma: no cover - exercised without the extra
        raise ImportError(
            "converting needs Rerun 0.38 or newer: install `livekit-portal[lerobot]`"
        ) from e

    path = Path(path)
    chunks = RrdReader(path).stream().to_chunks()
    schema_chunk = next((c for c in chunks if c.entity_path == "/portal/schema"), None)
    if schema_chunk is None:
        raise ValueError(f"{path.name} has no portal/schema: not written by RrdSink")
    (text,) = _texts(schema_chunk.to_record_batch(), "TextDocument:text")
    doc = json.loads(text)
    if "robot_schema" not in doc:
        raise ValueError(f"{path.name} was recorded before v0.4: it does not hold the robot's schema")
    robot = RobotSchema.parse(doc["robot_schema"])
    streams = {**robot.state, **robot.videos}
    resolved = _resolve_view(robot, streams, view)
    tick = _tick(resolved, robot)
    schema = Schema(
        session=doc.get("session", ""),
        state=[f for g in resolved.include if g in robot.state for f in robot.state[g].fields],
        action=list(robot.action_fields()),
        cameras=[name for name in resolved.include if name in robot.videos],
        view=resolved.name,
        fps=min(resolved.rate, streams[tick].rate),
    )

    archive = Archive(path, schema, robot, resolved)
    state_group = {f: g.name for g in robot.state.values() for f in g.fields}
    states: Dict[str, Dict[int, Dict[str, float]]] = {g: {} for g in robot.state}
    action_fields = set(schema.action)
    actions: Dict[Tuple[str, int], _Action] = {}
    for chunk in chunks:
        parts = _entity_parts(chunk.entity_path)
        if chunk.is_static or len(parts) < 2:
            continue
        batch = chunk.to_record_batch()
        root = parts[0]
        if root == "observation" and len(parts) == 2:
            name = parts[1]
            if name in archive._frames:
                archive._frames[name].add(_times(batch, "robot_time"), batch)
            elif name in state_group:
                series = states[state_group[name]]
                for ts, value in zip(_times(batch, "robot_time"), _scalars(batch)):
                    if ts is not None and value is not None:
                        series.setdefault(ts, {})[name] = value
        elif root == "action" and len(parts) == 3:
            sender, name = parts[1], parts[2]
            if name != "active" and name not in action_fields:
                continue
            for robot_us, action_us, value in zip(
                _times(batch, "robot_time"), _times(batch, "action_time"), _scalars(batch)
            ):
                if robot_us is None or action_us is None or value is None:
                    continue
                action = actions.setdefault((sender, action_us), _Action(sender, robot_us, action_us))
                if name == "active":
                    action.active = value != 0.0
                else:
                    action.values[name] = value
        elif root == "keypoints" and len(parts) == 2:
            payloads = _texts(batch, "payload")
            senders = _texts(batch, "sender")
            for ts, payload, sender in zip(_times(batch, "robot_time"), payloads, senders):
                if ts is None:
                    continue
                try:
                    payload = json.loads(payload or "{}")
                except ValueError:
                    payload = {}
                if not isinstance(payload, dict):
                    payload = {}
                archive.keypoints.append(Keypoint(parts[1], payload, ts, sender or ""))

    # A group's sample is the fields stamped together; a partial one is no sample.
    for name, group in robot.state.items():
        archive._states[name] = sorted(
            (ts, {f: values[f] for f in group.fields})
            for ts, values in states[name].items()
            if len(values) == len(group.fields)
        )
    for name, group in robot.action.items():
        archive._actions[name] = sorted(
            (
                _Action(a.sender, a.robot_us, a.action_us, a.active, {f: a.values[f] for f in group.fields})
                for a in actions.values()
                if all(f in a.values for f in group.fields)
            ),
            key=lambda a: (a.robot_us, a.action_us),
        )
    for frames in archive._frames.values():
        frames.finish()
    return archive


def _resolve_view(robot: RobotSchema, streams: Dict[str, Any], view: Optional[str]) -> View:
    if view is None:
        return next(iter(robot.views.values()))
    if view in robot.views:
        return robot.views[view]
    if view in streams:
        return View(name=view, rate=streams[view].rate, include=list(streams), tick=view)
    raise ValueError(
        f"no view, state group or camera named {view!r}; views: {list(robot.views)}, streams: {list(streams)}"
    )


def _entity_parts(path: str) -> List[str]:
    """An entity path's parts, unescaped."""
    parts, current, escaped = [], [], False
    for ch in path.lstrip("/"):
        if escaped:
            current.append(ch)
            escaped = False
        elif ch == "\\":
            escaped = True
        elif ch == "/":
            parts.append("".join(current))
            current = []
        else:
            current.append(ch)
    parts.append("".join(current))
    return parts


def _as_of(series: List[Any], ts_us: int, max_stale_us: int, key) -> Optional[Any]:
    i = bisect.bisect_right(series, ts_us, key=key) - 1
    if i < 0 or ts_us - key(series[i]) > max_stale_us:
        return None
    return series[i]


def _times(batch, timeline: str) -> List[Optional[int]]:
    """A timeline as integer microseconds. Rerun stores nanoseconds."""
    import pyarrow as pa

    if timeline not in batch.schema.names:
        return [None] * batch.num_rows
    values = batch.column(timeline).cast(pa.int64()).to_pylist()
    return [None if v is None else v // 1000 for v in values]


def _first(values: List[Any]) -> List[Any]:
    return [v[0] if isinstance(v, list) and v else None for v in values]


def _scalars(batch) -> List[Optional[float]]:
    return _first(batch.column("Scalars:scalars").to_pylist())


def _texts(batch, column: str) -> List[Optional[str]]:
    return _first(batch.column(column).to_pylist())


def _blob(batch, column: str, row: int) -> bytes:
    return batch.column(column)[row].values[0].values.to_numpy(zero_copy_only=False).tobytes()


def _decode(batch, row: int) -> np.ndarray:
    names = batch.schema.names
    if "EncodedImage:blob" in names:
        from PIL import Image

        with Image.open(io.BytesIO(_blob(batch, "EncodedImage:blob", row))) as image:
            return np.asarray(image.convert("RGB"))
    (fmt,) = batch.column("Image:format")[row].as_py()
    if fmt.get("color_model") != _RGB:
        raise ValueError(f"unsupported raw image format {fmt}")
    pixels = np.frombuffer(_blob(batch, "Image:buffer", row), dtype=np.uint8)
    return pixels.reshape(fmt["height"], fmt["width"], 3)
