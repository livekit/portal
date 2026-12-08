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
from typing import Any

from lerobot.robots.config import RobotConfig
from lerobot.robots.robot import Robot

from livekit.portal import (
    Operator as PortalOperator,
    RobotSchema,
    TimeSyncSource,
    frame_bytes_to_numpy_rgb,
)

from ._utils import split_observation_features

_log = logging.getLogger(__name__)


@RobotConfig.register_subclass("livekit")
@dataclass
class LiveKitRobotConfig(RobotConfig):
    url: str = ""
    token: str = ""
    # Off in setups where another participant decides who has control.
    auto_claim_control: bool = True

    view: str | None = None
    find_robot_timeout_s: float = 30.0

    # Features before ``connect()``. Motors are named without ``.pos``.
    motors: tuple[str, ...] = ()
    camera_names: tuple[str, ...] = ()
    camera_height: int = 480
    camera_width: int = 640
    observation_features: dict | None = None

    time_sync_source: TimeSyncSource = TimeSyncSource.PORTAL


class LiveKitRobot(Robot):
    """A remote physical robot, over a Portal session, as a local lerobot Robot.

    ``connect()`` reads the features from the robot's schema. Code that reads
    them before ``connect()`` needs them declared: pass the local ``teleop``
    or fill the config's ``motors`` / ``camera_names`` /
    ``observation_features``.
    """

    config_class = LiveKitRobotConfig
    name = "livekit"

    def __init__(
        self,
        config: LiveKitRobotConfig,
        teleop: Any | None = None,
    ) -> None:
        super().__init__(config)
        self.config = config

        camera_shape = (config.camera_height, config.camera_width, 3)
        cameras: dict = {name: camera_shape for name in config.camera_names}

        if teleop is not None:
            action_keys = sorted(getattr(teleop, "action_features", {}))
            if not action_keys:
                raise ValueError("local teleop has empty action_features")
        else:
            action_keys = sorted(f"{m}.pos" for m in config.motors)

        if config.observation_features:
            state_keys, obs_cameras = split_observation_features(config.observation_features)
            cameras.update(obs_cameras)
            action_keys = action_keys or state_keys
        else:
            # lerobot convention: state mirrors action.
            state_keys = action_keys

        self._obs_features = {**{k: float for k in state_keys}, **cameras}
        self._act_features = {k: float for k in action_keys}

        self._portal: PortalOperator | None = None
        self._schema: RobotSchema | None = None
        self._loop: asyncio.AbstractEventLoop | None = None
        self._loop_thread: threading.Thread | None = None
        self._connected = False
        self._last_observation_timestamp_us: int | None = None

    @property
    def observation_features(self) -> dict:
        return self._obs_features

    @property
    def action_features(self) -> dict:
        return self._act_features

    @property
    def schema(self) -> RobotSchema | None:
        """The remote robot's Portal schema. ``None`` until connected."""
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
                "LiveKitRobotConfig.url and .token are required; mint an"
                " operator-side token with can_update_own_metadata=True"
                " before calling connect()."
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
            self._portal = PortalOperator(time_sync_source=self.config.time_sync_source)
            self._run(self._portal.connect(self.config.url, self.config.token))
            robot = self._run(
                self._portal.find_robot_participant(timeout=self.config.find_robot_timeout_s)
            )
            schema = robot.get_schema()
            obs: dict = {name: float for name in schema.state_fields()}
            for name, video in schema.videos.items():
                declared = self._obs_features.get(name)
                if video.width:
                    obs[name] = (video.height, video.width, 3)
                else:
                    # The schema does not give the size: keep the declared one.
                    obs[name] = (
                        declared
                        if isinstance(declared, tuple)
                        else (self.config.camera_height, self.config.camera_width, 3)
                    )
            act: dict = {name: float for name in schema.action_fields()}

            for kind, declared, found in (
                ("observation", self._obs_features, obs),
                ("action", self._act_features, act),
            ):
                if declared and declared != found:
                    _log.warning(
                        "%s features declared before connect() differ from the robot's"
                        " schema, which is used from here on (missing on the robot: %s,"
                        " not declared: %s)",
                        kind,
                        sorted(set(declared) - set(found)),
                        sorted(set(found) - set(declared)),
                    )
            self._schema, self._obs_features, self._act_features = schema, obs, act
            if self.config.auto_claim_control:
                # Without a claim the robot drops every action.
                local_id = self._portal.identity
                if local_id is not None:
                    self._run(self._portal.set_active_operator(local_id))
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

    def get_observation(self) -> dict[str, Any]:
        """Latest observation of ``config.view``: state fields as floats,
        cameras as ``(H, W, 3)`` uint8 RGB. Empty until the first one."""
        if self._portal is None:
            return {}
        obs = self._portal.get_observation(self.config.view)
        if obs is None:
            return {}
        self._last_observation_timestamp_us = obs.timestamp_us
        out: dict[str, Any] = {name: float(value) for name, value in obs.state.items()}
        for cam, frame in obs.frames.items():
            out[cam] = frame_bytes_to_numpy_rgb(frame.data, frame.width, frame.height)
        return out

    @property
    def last_observation_timestamp_us(self) -> int | None:
        """On the robot's clock, in µs. ``None`` before the first observation."""
        return self._last_observation_timestamp_us

    def get_time_us(self) -> int | None:
        """On the robot's clock, in µs. ``None`` when disconnected."""
        if self._portal is None:
            return None
        return self._portal.get_time_us()

    def get_metrics(self):
        """The Portal's metrics. ``None`` when disconnected."""
        if self._portal is None:
            return None
        return self._portal.get_metrics()

    def send_action(self, action: dict[str, Any]) -> dict[str, Any]:
        """Returns ``action`` unchanged. Keys the robot's schema does not
        declare are ignored."""
        if self._portal is None or not self._connected:
            return action
        values = {k: action[k] for k in self._act_features if k in action}
        if values:
            self._portal.send_action(values)
        return action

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
