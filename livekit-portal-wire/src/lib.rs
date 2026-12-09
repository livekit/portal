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

//! Depends on nothing else in Portal, so another product can read or write a
//! group from this crate alone.

pub mod dtype;
pub mod encoding;
pub mod names;
pub mod schema;

pub use dtype::DType;
pub use encoding::{
    ActionSample, GroupValues, decode_action, decode_group, encode_action, encode_group,
};
pub use names::{
    FRAME_ENCODING, GroupKind, PROTOCOL_VERSION, SCHEMA_ENCODING, TELEMETRY_TRACK,
    parse_track_name, schema_name, track_name,
};
pub use schema::{
    Codec, DEFAULT_RPC_TIMEOUT, DeclaredRpcs, Field, Group, Meta, ParticipantSchema, RobotSchema,
    Rpc, SchemaError, StallBehavior, Video, View,
};

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum WireError {
    #[error("expected {expected} bytes, got {got}")]
    Length { expected: usize, got: usize },
    #[error("expected {expected} values, got {got}")]
    ValueCount { expected: usize, got: usize },
    #[error("a bool is 0 or 1, got {0}")]
    Bool(u8),
}
