// Copyright 2026 LiveKit, Inc.
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     http://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

mod base;
#[doc(hidden)]
pub mod clock;
pub mod error;
pub mod frame;
mod groups;
pub mod io;
pub mod keypoint;
pub mod metrics;
#[doc(hidden)]
pub mod placeholder;
mod remote;
mod robot;
pub mod rpc;
pub mod session;
#[doc(hidden)]
pub mod sync;
pub mod types;

use std::sync::Arc;

pub use livekit_portal_wire as wire;
pub use livekit_portal_wire::{
    Codec, DType, Field, Group, Meta, PROTOCOL_VERSION, RobotSchema, Rpc, SchemaError,
    StallBehavior, Video, View,
};

pub use base::{SendKeypoint, SendTelemetry};
pub use error::{PortalError, PortalResult};
pub use frame::FramePayload;
pub use io::{
    Connect, Event, Input, OpId, Output, Packet, RobotInfo, RpcId, RpcRequest,
    SET_ACTIVE_OPERATOR_RPC, Step,
};
pub use keypoint::Keypoint;
pub use metrics::{
    PolicyMetrics, PortalMetrics, RttMetrics, SyncMetrics, TimeSyncMetrics, TransportMetrics,
};
pub use remote::{RemoteCore, RemoteInit, SendAction};
pub use robot::{RobotCore, RobotInit, SendState, SendVideoFrame};
pub use rpc::{RpcError, RpcHandler, RpcInvocationData};
pub use session::{PeerId, Presence};
pub use types::{
    Action, ActionSubscription, GroupSample, Observation, Options, Role, Source, State, Telemetry,
    TimeSyncSource, TypedValue, Values, VideoFrameData,
};

use base::{Base, PerformRpc as BasePerformRpc, sorted};
use metrics::MetricsRegistry;

pub struct PerformRpc {
    pub to: Option<PeerId>,
    pub method: String,
    pub payload: String,
    pub timeout_ms: Option<u32>,
    pub now_us: u64,
}

pub enum PortalCore<F> {
    Robot(RobotCore<F>),
    Remote(RemoteCore<F>),
}

impl<F: FramePayload> PortalCore<F> {
    pub fn robot(&mut self) -> PortalResult<&mut RobotCore<F>> {
        match self {
            PortalCore::Robot(robot) => Ok(robot),
            PortalCore::Remote(remote) => Err(PortalError::WrongRole(remote.base().role)),
        }
    }

    pub fn remote(&mut self) -> PortalResult<&mut RemoteCore<F>> {
        match self {
            PortalCore::Remote(remote) => Ok(remote),
            PortalCore::Robot(_) => Err(PortalError::WrongRole(Role::Robot)),
        }
    }

    fn base(&self) -> &Base<F> {
        match self {
            PortalCore::Robot(robot) => robot.base(),
            PortalCore::Remote(remote) => remote.base(),
        }
    }

    fn base_mut(&mut self) -> &mut Base<F> {
        match self {
            PortalCore::Robot(robot) => robot.base_mut(),
            PortalCore::Remote(remote) => remote.base_mut(),
        }
    }

    pub fn connect(&mut self, input: Connect) -> PortalResult<Vec<Output<F>>> {
        match self {
            PortalCore::Robot(robot) => robot.connect(input),
            PortalCore::Remote(remote) => remote.connect(input),
        }
    }

    pub fn disconnect(&mut self) -> Vec<Output<F>> {
        match self {
            PortalCore::Robot(robot) => robot.disconnect(),
            PortalCore::Remote(remote) => remote.disconnect(),
        }
    }

    pub fn handle(&mut self, step: Step<'_, F>) -> Vec<Output<F>> {
        match self {
            PortalCore::Robot(robot) => robot.handle(step),
            PortalCore::Remote(remote) => remote.handle(step),
        }
    }

    pub fn send_telemetry(&mut self, input: SendTelemetry<'_>) -> PortalResult<Vec<Output<F>>> {
        match self {
            PortalCore::Robot(robot) => robot.send_telemetry(input),
            PortalCore::Remote(remote) => remote.send_telemetry(input),
        }
    }

    pub fn send_keypoint(&mut self, input: SendKeypoint<'_>) -> PortalResult<Vec<Output<F>>> {
        match self {
            PortalCore::Robot(robot) => robot.send_keypoint(input),
            PortalCore::Remote(remote) => remote.send_keypoint(input),
        }
    }

    /// The outcome arrives as `Event::RpcResult` for the returned id.
    pub fn perform_rpc(&mut self, input: PerformRpc) -> PortalResult<(OpId, Vec<Output<F>>)> {
        let PerformRpc { to, method, payload, timeout_ms, now_us } = input;
        let default = match self {
            PortalCore::Robot(_) => self.active_operator(),
            PortalCore::Remote(_) => self.robot_identity(),
        };
        let base = self.base_mut();
        base.now_us = now_us;
        let id = base.perform_rpc(BasePerformRpc { to, default, method, payload, timeout_ms })?;
        Ok((id, std::mem::take(&mut base.out)))
    }

    pub fn local_presence(&self) -> Presence {
        match self {
            PortalCore::Robot(robot) => robot.local_presence(),
            PortalCore::Remote(remote) => remote.local_presence(),
        }
    }

    pub fn role(&self) -> Role {
        self.base().role
    }

    pub fn options(&self) -> &Options {
        &self.base().options
    }

    pub fn local_identity(&self) -> Option<&str> {
        self.base().local_peer.as_deref()
    }

    pub fn active_operator(&self) -> Option<PeerId> {
        self.base().roster.active_operator.clone()
    }

    pub fn operators(&self) -> Vec<PeerId> {
        sorted(&self.base().roster.operators)
    }

    pub fn observers(&self) -> Vec<PeerId> {
        sorted(&self.base().roster.observers)
    }

    pub fn robot_identity(&self) -> Option<PeerId> {
        self.base().roster.robot.clone()
    }

    /// The robot's clock, as this peer estimates it.
    pub fn now_us(&mut self, raw_us: u64) -> u64 {
        self.base_mut().clock.now(raw_us)
    }

    pub fn time_synced(&self) -> bool {
        self.base().clock.is_synced()
    }

    pub fn metrics_registry(&self) -> &Arc<MetricsRegistry> {
        &self.base().metrics
    }

    pub fn metrics(&self) -> PortalMetrics {
        let mut snapshot = self.base().metrics.snapshot();
        snapshot.time_sync = self.base().clock.metrics();
        snapshot
    }

    pub fn reset_metrics(&mut self) {
        let base = self.base_mut();
        base.metrics.reset();
        base.clock.reset_counters();
    }
}
