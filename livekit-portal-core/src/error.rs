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

    #[error("no peer in the room")]
    NoPeer,
    #[error("no {role} '{identity}' in the room, or its schema has not arrived")]
    NoParticipant { role: &'static str, identity: String },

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

    #[error("the robot's schema differs from the one expected here: {}", .0.join("; "))]
    SchemaMismatch(Vec<String>),

    #[error("the robot's schema could not be fetched: {0}")]
    SchemaFetch(String),

    #[error("the robot's schema cannot be used: {0}")]
    RobotRejected(String),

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

    #[error("unknown video track: {name}")]
    UnknownVideoTrack { name: String },

    #[error("wrong frame size: expected {expected} bytes, got {got}")]
    WrongFrameSize { expected: usize, got: usize },

    #[error("invalid frame dimensions: width={width}, height={height} (must both be even)")]
    InvalidFrameDimensions { width: u32, height: u32 },

    #[error("operation not available for role {0:?}")]
    WrongRole(Role),

    #[error(
        "field '{field}' is declared {expected:?} but was sent as {got}; use the matching \
         TypedValue variant or change the dtype"
    )]
    DtypeMismatch { field: String, expected: DType, got: &'static str },

    #[error("rpc '{method}' is declared in the schema but has no handler registered")]
    RpcWithoutHandler { method: String },

    #[error("{0}")]
    Rpc(RpcError),

    #[error(
        "no clock sync with the robot within {0} ms; is it in the room, with the same E2EE key \
         and Portal version?"
    )]
    TimeSyncTimeout(u32),
}
