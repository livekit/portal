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

import asyncio
import logging
import threading
from dataclasses import dataclass
from typing import Any, Callable

import numpy as np
from lerobot.teleoperators.config import TeleoperatorConfig
from lerobot.teleoperators.teleoperator import Teleoperator

from livekit.portal import Robot as PortalRobot, RobotSchema

from ._utils import split_observation_features

logger = logging.getLogger(__name__)

GROUP = "default"


@TeleoperatorConfig.register_subclass("livekit")
@dataclass
class LiveKitTeleoperatorConfig(TeleoperatorConfig):
    url: str = ""
    token: str = ""
    # Hz, of every group and camera. Call ``send_feedback`` at least this often.
    fps: int = 30

    schema: str | None = None

    motors: tuple[str, ...] = ()
    camera_names: tuple[str, ...] = ()

    video_codec: str = "h264"
    video_max_bitrate_kbps: int | None = None

    video_simulcast: bool = False
    video_screencast: bool = False

    action_max_age_ms: int | None = None
    reuse_stale_frames: bool = False


class LiveKitTeleoperator(Teleoperator):
    """Runs on the physical robot: publishes its observations and returns
    the operator's actions.

    The Portal schema comes from the local ``robot``'s features, else from
    ``config.motors`` + ``config.camera_names``, else from ``config.schema``.
    ``rpc_handlers`` are declared as RPCs under their keys, as ``@robot.rpc``
    takes them: type-hinted, with a docstring.
    """

    config_class = LiveKitTeleoperatorConfig
    name = "livekit"

    def __init__(
        self,
        config: LiveKitTeleoperatorConfig,
        robot: Any | None = None,
        rpc_handlers: dict[str, Callable[..., Any]] | None = None,
    ) -> None:
        super().__init__(config)
        self.config = config
        self._rpc_handlers = dict(rpc_handlers or {})

        if config.schema:
            self._schema_source: str | dict = config.schema
        else:
            if robot is not None:
                obs_features = dict(getattr(robot, "observation_features", {}))
                act_features = dict(getattr(robot, "action_features", {}))
                if not obs_features and not act_features:
                    raise ValueError(
                        "local robot has empty observation_features /"
                        " action_features; cannot infer schema"
                    )
                state_keys, cameras = split_observation_features(obs_features)
                action_keys = sorted(act_features)
            elif config.motors or config.camera_names:
                state_keys = action_keys = sorted(f"{m}.pos" for m in config.motors)
                cameras = {name: () for name in config.camera_names}
            else:
                raise ValueError(
                    "LiveKitTeleoperator needs a local Robot instance, config.motors /"
                    " config.camera_names, or config.schema to derive its schema"
                )

            def group(keys: list[str], **options: Any) -> list[dict]:
                fields = [{"name": k, "dtype": "f64"} for k in keys]
                if not keys:
                    return []
                return [{"group": GROUP, "rate": config.fps, **options, "fields": fields}]

            videos = []
            for name, shape in cameras.items():
                video: dict[str, Any] = {
                    "name": name, "codec": config.video_codec, "rate": config.fps,
                }
                # An unknown or odd-sized shape is left out: Portal takes even sizes.
                if len(shape) == 3 and shape[0] % 2 == 0 and shape[1] % 2 == 0:
                    video["height"], video["width"] = shape[0], shape[1]
                if config.video_max_bitrate_kbps is not None:
                    video["max_bitrate_kbps"] = config.video_max_bitrate_kbps
                if config.video_simulcast:
                    video["simulcast"] = True
                if config.video_screencast:
                    video["screencast"] = True
                if config.reuse_stale_frames:
                    video["stall_behavior"] = "hold"
                videos.append(video)

            max_age = (
                {} if config.action_max_age_ms is None
                else {"max_age_ms": config.action_max_age_ms}
            )
            self._schema_source = {
                "version": 2,
                "role": "robot",
                "state": group(state_keys),
                "action": group(action_keys, **max_age),
                "videos": videos,
            }
        self._schema = RobotSchema.parse(self._schema_source)
        if config.schema and robot is not None:
            obs_features = getattr(robot, "observation_features", {})
            act_features = getattr(robot, "action_features", {})
            unknown = (
                [k for k in self._schema.state_fields() if k not in obs_features]
                + [k for k in self._schema.videos if k not in obs_features]
                + [k for k in self._schema.action_fields() if k not in act_features]
            )
            if unknown:
                raise ValueError(
                    f"config.schema names keys the local robot does not have: {unknown}"
                )

        self._state_keys = list(self._schema.state_fields())
        self._act_features: dict = {k: float for k in self._schema.action_fields()}
        self._feedback_features: dict = {k: float for k in self._state_keys}
        for name, video in self._schema.videos.items():
            self._feedback_features[name] = (video.height, video.width, 3) if video.width else ()

        self._portal: PortalRobot | None = None
        self._loop: asyncio.AbstractEventLoop | None = None
        self._loop_thread: threading.Thread | None = None
        self._connected = False

    @property
    def action_features(self) -> dict:
        return self._act_features

    @property
    def feedback_features(self) -> dict:
        return self._feedback_features

    @property
    def schema(self) -> RobotSchema:
        """The Portal schema this robot announces."""
        return self._schema

    @property
    def is_connected(self) -> bool:
        return self._connected

    @property
    def is_calibrated(self) -> bool:
        return True

    def calibrate(self) -> None:
        pass

    def configure(self) -> None:
        pass

    def connect(self, calibrate: bool = True) -> None:
        if self._connected:
            return
        if not self.config.url or not self.config.token:
            raise RuntimeError(
                "LiveKitTeleoperatorConfig.url and .token are required; mint"
                " a robot-side token with can_update_own_metadata=True before"
                " calling connect()."
            )

        self._loop = asyncio.new_event_loop()
        started = threading.Event()

        def _runner() -> None:
            asyncio.set_event_loop(self._loop)
            started.set()
            self._loop.run_forever()

        self._loop_thread = threading.Thread(
            target=_runner, name="livekit-portal-loop", daemon=True
        )
        self._loop_thread.start()
        started.wait()
        try:
            self._portal = PortalRobot(self._schema_source)
            for method, handler in self._rpc_handlers.items():
                self._portal.rpc(name=method)(handler)
            self._run(self._portal.connect(self.config.url, self.config.token))
        except BaseException:
            self._portal = None
            self._stop_loop()
            raise
        self._connected = True

    def disconnect(self) -> None:
        if not self._connected:
            return
        try:
            if self._portal is not None:
                self._run(self._portal.disconnect())
        finally:
            if self._portal is not None:
                self._portal.close()
                self._portal = None
            self._stop_loop()
            self._connected = False

    def get_action(self) -> dict[str, Any]:
        """Latest action from the operator in control. Empty when there is
        none or it is older than the action group's max age: stop."""
        if self._portal is None:
            return {}
        out: dict[str, Any] = {}
        for action in self._portal.get_action().values():
            out.update(action.values)
        return out

    def send_feedback(self, feedback: dict[str, Any]) -> None:
        """``feedback`` is what ``robot.get_observation()`` returns. Unknown
        keys are ignored. State and frames of one call share one timestamp."""
        if self._portal is None or not self._connected:
            return
        timestamp_us = self._portal.get_time_us()

        state = {k: feedback[k] for k in self._state_keys if k in feedback}
        if state:
            self._portal.send_state(state, timestamp_us=timestamp_us)

        for cam in self._schema.videos:
            frame = feedback.get(cam)
            if frame is None:
                continue
            if not isinstance(frame, np.ndarray):
                raise TypeError(
                    f"camera feedback '{cam}' must be np.ndarray (H, W, 3)"
                    f" uint8 RGB; got {type(frame).__name__}"
                )
            self._portal.send_video_frame(cam, frame, timestamp_us=timestamp_us)

        if logger.isEnabledFor(logging.DEBUG):
            skipped = [k for k in feedback if k not in self._feedback_features]
            if skipped:
                logger.debug("send_feedback: skipped %d unknown key(s): %s", len(skipped), skipped)


    def _stop_loop(self) -> None:
        if self._loop is None:
            return
        self._loop.call_soon_threadsafe(self._loop.stop)
        if self._loop_thread is not None:
            self._loop_thread.join(timeout=5.0)
        self._loop.close()
        self._loop = None
        self._loop_thread = None

    def _run(self, coro):
        assert self._loop is not None, "background loop not started"
        return asyncio.run_coroutine_threadsafe(coro, self._loop).result()
