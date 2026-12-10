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

use livekit_portal_wire::{DType, SchemaError};
use thiserror::Error;

use crate::io::RPC_NO_ROBOT;
use crate::rpc::RpcError;
use crate::types::Role;

pub type PortalResult<T> = Result<T, PortalError>;

#[derive(Error, Debug)]
pub enum PortalError {
    #[error("room error: {0}")]
    Room(String),

    #[error("already connected")]
    AlreadyConnected,

    #[error("not connected")]
    NotConnected,

    #[error("no robot in the room yet, or its schema has not arrived")]
    NoRobot,

    /// `perform_rpc` without a destination, in a room with no other Portal peer.
    #[error("no peer in the room")]
    NoPeer,
    #[error("no operator or observer '{0}' in the room, or its schema has not arrived")]
    NoParticipant(String),

    #[error(
        "the room has several remote participants and none is the obvious peer; pass the \
         destination explicitly"
    )]
    AmbiguousPeer,

    #[error(transparent)]
    Schema(#[from] SchemaError),

    #[error("cannot read the schema file {path}: {source}")]
    SchemaFile {
        path: String,
        #[source]
        source: std::io::Error,
    },

    #[error("the schema declares no telemetry fields")]
    NoTelemetrySchema,

    #[error("unknown group: {name}")]
    UnknownGroup { name: String },

    #[error("unknown field: {name}")]
    UnknownField { name: String },

    #[error("group '{group}' is missing fields: {}", .fields.join(", "))]
    MissingFields { group: String, fields: Vec<String> },

    #[error("unknown view: {name}")]
    UnknownView { name: String },

    #[error("invalid view: {0}")]
    InvalidView(String),

    #[error("unknown video: {name}")]
    UnknownVideo { name: String },

    #[error("wrong frame size: expected {expected} bytes, got {got}")]
    WrongFrameSize { expected: usize, got: usize },

    #[error("invalid frame dimensions: width={width}, height={height} (must both be even)")]
    InvalidFrameDimensions { width: u32, height: u32 },

    #[error("operation not available for role {0:?}")]
    WrongRole(Role),

    /// `got` is the value as sent, such as `true` or `0.5`.
    #[error("field '{field}' is declared {} but was sent {got}", expected.name())]
    DtypeMismatch { field: String, expected: DType, got: String },

    #[error("invalid keypoint: {0}")]
    InvalidKeypoint(String),

    #[error("RPCs are declared before connect")]
    RpcAfterConnect,

    #[error("{0}")]
    InvalidRpc(String),

    #[error("{0}")]
    Rpc(RpcError),

    #[error(
        "no clock sync with the robot within {0} ms; is it in the room, with the same E2EE key \
         and Portal version?"
    )]
    TimeSyncTimeout(u32),
}

/// A failed call: `NoRobot` when an operator's or observer's `set_active_operator` found no robot
/// to ask, `Rpc` otherwise.
impl From<RpcError> for PortalError {
    fn from(e: RpcError) -> Self {
        match e.code {
            RPC_NO_ROBOT => PortalError::NoRobot,
            _ => PortalError::Rpc(e),
        }
    }
}
