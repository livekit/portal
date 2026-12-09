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
    Codec, DEFAULT_RPC_TIMEOUT, DType, Field, Group, Meta, PROTOCOL_VERSION, ParticipantSchema,
    RobotSchema, Rpc, SchemaError, StallBehavior, Video, View,
};

pub use base::{SendKeypoint, SendTelemetry};
pub use error::{PortalError, PortalResult};
pub use frame::FramePayload;
pub use io::{
    Connect, Event, Input, OpId, Output, Packet, ParticipantInfo, RPC_APPLICATION_ERROR,
    RPC_NO_ROBOT, RPC_NOT_AUTHORIZED, RobotInfo, RpcId, RpcRequest, SET_ACTIVE_OPERATOR_RPC, Step,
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

use base::{Base, Call};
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
            PortalCore::Remote(remote) => Err(PortalError::WrongRole(remote.base.role)),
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
            PortalCore::Robot(robot) => &robot.base,
            PortalCore::Remote(remote) => &remote.base,
        }
    }

    fn base_mut(&mut self) -> &mut Base<F> {
        match self {
            PortalCore::Robot(robot) => &mut robot.base,
            PortalCore::Remote(remote) => &mut remote.base,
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
        let base = self.base_mut();
        base.send_telemetry(input)?;
        Ok(std::mem::take(&mut base.out))
    }

    pub fn send_keypoint(&mut self, input: SendKeypoint<'_>) -> PortalResult<Vec<Output<F>>> {
        let base = self.base_mut();
        base.send_keypoint(input)?;
        Ok(std::mem::take(&mut base.out))
    }

    /// The outcome arrives as `Event::RpcResult` for the returned id. Without `timeout_ms` the
    /// caller waits the timeout the destination declared for `method`, if it declared one.
    pub fn perform_rpc(&mut self, input: PerformRpc) -> PortalResult<(OpId, Vec<Output<F>>)> {
        let PerformRpc { to, method, payload, timeout_ms, now_us } = input;
        let default = match self {
            PortalCore::Robot(_) => self.get_active_operator(),
            PortalCore::Remote(_) => self.robot_identity(),
        };
        let to = self.base().rpc_destination(to.or(default))?;
        let timeout_ms = timeout_ms.or_else(|| {
            let rpc = self.peer_rpcs(&to).iter().find(|r| r.name == method)?;
            Some(u32::try_from(rpc.timeout.as_millis()).unwrap_or(u32::MAX))
        });
        let base = self.base_mut();
        base.now_us = now_us;
        let id = base.next_op();
        base.send_rpc(id, Call { to, method, payload, timeout_ms });
        Ok((id, std::mem::take(&mut base.out)))
    }

    /// The RPCs `peer` declared, as far as its schema has arrived: the robot's, an operator's
    /// or an observer's.
    pub fn peer_rpcs(&self, peer: &str) -> &[Rpc] {
        if let PortalCore::Remote(remote) = self
            && let Some(robot) = remote.robot().filter(|robot| robot.identity == peer)
        {
            return &robot.schema.rpcs;
        }
        let schema = self.base().participant(peer).and_then(|p| p.schema.as_ref());
        schema.map_or(&[], |schema| &schema.rpcs)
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

    /// The operators or observers ready to be read, sorted by identity. Excludes this peer.
    pub fn get_participants(&self, role: Role) -> Vec<Arc<ParticipantInfo>> {
        self.base().participants(role)
    }

    /// An operator's or observer's own schema: its text and parsed form.
    pub fn get_own_schema(&self) -> Option<(Arc<str>, Arc<ParticipantSchema>)> {
        self.base().own_schema.as_ref().map(|own| (own.yaml.clone(), own.schema.clone()))
    }

    /// Before the first connect only: it is added to the schema this peer stores.
    pub fn declare_rpc(&mut self, rpc: Rpc) -> PortalResult<()> {
        match self {
            PortalCore::Robot(robot) => robot.declare_rpc(rpc),
            PortalCore::Remote(remote) => remote.base.declare_own_rpc(rpc),
        }
    }

    /// The RPCs this peer declared.
    pub fn declared_rpcs(&self) -> &[Rpc] {
        match self {
            PortalCore::Robot(robot) => &robot.schema().rpcs,
            PortalCore::Remote(remote) => {
                remote.base.own_schema.as_ref().map_or(&[], |own| &own.schema.rpcs)
            }
        }
    }

    pub fn options(&self) -> &Options {
        &self.base().options
    }

    pub fn identity(&self) -> Option<&str> {
        self.base().local_peer.as_deref()
    }

    pub fn get_active_operator(&self) -> Option<PeerId> {
        self.base().roster.active_operator.clone()
    }

    pub fn observers(&self) -> Vec<PeerId> {
        let mut observers: Vec<PeerId> = self.base().roster.observers.iter().cloned().collect();
        observers.sort();
        observers
    }

    pub fn robot_identity(&self) -> Option<PeerId> {
        self.base().roster.robot.clone()
    }

    /// The robot's clock, as this peer estimates it.
    pub fn get_time_us(&mut self, raw_us: u64) -> u64 {
        self.base_mut().clock.now(raw_us)
    }

    pub fn is_time_synced(&self) -> bool {
        self.base().clock.is_synced()
    }

    pub fn metrics_registry(&self) -> &Arc<MetricsRegistry> {
        &self.base().metrics
    }

    pub fn get_metrics(&self) -> PortalMetrics {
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
