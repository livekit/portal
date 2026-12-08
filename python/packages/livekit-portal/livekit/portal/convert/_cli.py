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

import argparse
from pathlib import Path
from typing import List

from . import OUTPUTS
from ._archive import EpisodeRule, Selection, read_archive
from ._writer import DatasetSpec


def add_parser(subparsers) -> None:
    parser = subparsers.add_parser(
        "convert",
        help="convert .rrd recordings into a training dataset",
        description="Convert RrdSink .rrd recordings into one training dataset.",
        epilog="Episodes follow a keypoint convention: 'recording' (payload "
               "{\"task_description\": ...}) opens one, 'idle' closes it, 'discard' "
               "drops it. See docs/04-recording.md.",
    )
    parser.add_argument("paths", nargs="+", help=".rrd files, or directories holding them")
    parser.add_argument("--output", required=True, choices=sorted(OUTPUTS), help="dataset format")
    parser.add_argument("--view", default=None,
                        help="the view whose observations become rows, or a state group or "
                             "camera to tick every stream by (default: the robot's first view)")
    parser.add_argument("--fps", type=int, default=None,
                        help="dataset fps (default: the view's rate)")
    parser.add_argument("--episode-start", default="recording",
                        help="keypoint type that opens an episode (default: recording)")
    parser.add_argument("--episode-end", default="idle",
                        help="keypoint type that closes one (default: idle)")
    parser.add_argument("--episode-discard", default="discard",
                        help="keypoint type that closes one and drops it (default: discard)")
    parser.add_argument("--task", default="",
                        help="task for episodes whose keypoint has no task_description")
    parser.add_argument("--sender", default=None,
                        help="take this sender's actions (default: whichever was active)")
    parser.add_argument("--max-stale-ms", type=int, default=None,
                        help="how old any sample may be to go into a row "
                             "(default: each stream's own max_age_ms)")
    parser.add_argument("--dry-run", action="store_true",
                        help="report what each archive holds and write nothing")
    for output in OUTPUTS.values():
        output.add_arguments(parser.add_argument_group(f"--output {output.name}", output.help))
    parser.set_defaults(run=run)


def run(args: argparse.Namespace) -> int:
    # Sorted: `RrdSink` names archives by start time.
    paths: List[Path] = []
    for raw in args.paths:
        path = Path(raw).expanduser()
        if path.is_dir():
            paths.extend(sorted(path.glob("*.rrd")))
        elif path.suffix == ".rrd":
            paths.append(path)
        else:
            print(f"[convert] skipping {path}: not a .rrd or a directory")
    if not paths:
        print("[convert] no .rrd archives found")
        return 1

    rule = EpisodeRule(start=args.episode_start, end=args.episode_end,
                       discard=args.episode_discard, default_task=args.task)
    stale = args.max_stale_ms
    selection = Selection(sender=args.sender, max_stale_us=None if stale is None else stale * 1000)
    archives = [read_archive(path, args.view) for path in paths]
    for archive in archives:
        episodes = archive.episodes(rule)
        print(f"[convert] {archive.path.name}: {len(episodes)} episodes, "
              f"view={archive.schema.view!r}, cameras={archive.schema.cameras}, senders={archive.senders}")

    # A mismatch would otherwise convert with columns dropped or misnamed.
    schema = archives[0].schema
    conflicts = [
        f"{archive.path.name}: {label} {getattr(archive.schema, label)}, "
        f"but {archives[0].path.name} has {getattr(schema, label)}"
        for archive in archives[1:]
        for label in ("state", "action", "cameras")
        if getattr(schema, label) != getattr(archive.schema, label)
    ]
    if conflicts:
        print("[convert] these archives cannot share one dataset:")
        for line in conflicts:
            print(f"[convert]   {line}")
        return 1
    if args.dry_run:
        return 0

    shapes = {}
    for camera in schema.cameras:
        shape = next((s for a in archives if (s := a.frame_shape(camera)) is not None), None)
        if shape is None:
            raise ValueError(f"camera {camera!r} has no frames in any archive")
        shapes[camera] = shape
    fps = args.fps
    if fps is None:
        fps = round(schema.fps)
        print(f"[convert] fps={fps}, from view {schema.view!r}")
    spec = DatasetSpec(schema=schema, fps=fps, frame_shapes=shapes)
    writer = OUTPUTS[args.output].from_args(args)
    writer.open(spec)
    episodes = rows = 0
    try:
        for archive in archives:
            for number, episode in enumerate(archive.episodes(rule), start=1):
                written = writer.write_episode(episode, archive.rows(episode, selection))
                print(f"[convert]   {archive.path.name} #{number}: {written} rows, task={episode.task!r}")
                episodes += bool(written)
                rows += written
    finally:
        writer.close()
    print(f"[convert] wrote {episodes} episodes, {rows} rows")
    return 0 if rows else 1

