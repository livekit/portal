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

use std::collections::HashMap;

use bytes::Bytes;
use livekit_portal_wire::{DType, Field, Meta};

/// A participant's role comes from its presence, never from a schema.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Role {
    Robot,
    Operator,
    Observer,
}

impl Role {
    pub fn name(self) -> &'static str {
        match self {
            Role::Robot => "robot",
            Role::Operator => "operator",
            Role::Observer => "observer",
        }
    }
}

/// Values travel as `f64` inside the core (every integer dtype fits its 53-bit mantissa); this is
/// the typed form handed to user code.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum TypedValue {
    F64(f64),
    F32(f32),
    I32(i32),
    I16(i16),
    I8(i8),
    U32(u32),
    U16(u16),
    U8(u8),
    Bool(bool),
}

impl TypedValue {
    /// A plain cast: the value has been through `DType::encode`/`decode`, so it is in range.
    pub fn from_f64(v: f64, dtype: DType) -> Self {
        match dtype {
            DType::F64 => TypedValue::F64(v),
            DType::F32 => TypedValue::F32(v as f32),
            DType::I32 => TypedValue::I32(v as i32),
            DType::I16 => TypedValue::I16(v as i16),
            DType::I8 => TypedValue::I8(v as i8),
            DType::U32 => TypedValue::U32(v as u32),
            DType::U16 => TypedValue::U16(v as u16),
            DType::U8 => TypedValue::U8(v as u8),
            DType::Bool => TypedValue::Bool(v != 0.0 && !v.is_nan()),
        }
    }

    pub fn dtype(self) -> DType {
        match self {
            TypedValue::F64(_) => DType::F64,
            TypedValue::F32(_) => DType::F32,
            TypedValue::I32(_) => DType::I32,
            TypedValue::I16(_) => DType::I16,
            TypedValue::I8(_) => DType::I8,
            TypedValue::U32(_) => DType::U32,
            TypedValue::U16(_) => DType::U16,
            TypedValue::U8(_) => DType::U8,
            TypedValue::Bool(_) => DType::Bool,
        }
    }

    pub fn as_f64(self) -> f64 {
        match self {
            TypedValue::F64(v) => v,
            TypedValue::F32(v) => v as f64,
            TypedValue::I32(v) => v as f64,
            TypedValue::I16(v) => v as f64,
            TypedValue::I8(v) => v as f64,
            TypedValue::U32(v) => v as f64,
            TypedValue::U16(v) => v as f64,
            TypedValue::U8(v) => v as f64,
            TypedValue::Bool(v) => {
                if v {
                    1.0
                } else {
                    0.0
                }
            }
        }
    }
}

/// In schema order when the core builds it.
pub type Values = indexmap::IndexMap<String, TypedValue>;

pub fn to_values(fields: &[Field], values: &[f64]) -> Values {
    fields
        .iter()
        .zip(values)
        .map(|(field, value)| (field.name.clone(), TypedValue::from_f64(*value, field.dtype)))
        .collect()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Source {
    /// Within `max_age`.
    Live,
    /// Older than `max_age`, delivered anyway (`stall_behavior: hold`), with its own timestamp.
    Held,
    /// Not a measurement: zeros or a placeholder image (`stall_behavior: omit`).
    Omitted,
}

#[derive(Debug, Clone, PartialEq)]
pub struct State {
    pub group: String,
    pub values: Values,
    pub timestamp_us: u64,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Action {
    pub group: String,
    pub values: Values,
    pub timestamp_us: u64,
    /// Timestamp of the observation this action answers.
    pub in_reply_to_ts_us: Option<u64>,
    pub sender: String,
    /// `false`: a shadow action the robot ignored, seen only with `ActionSubscription::All`.
    pub active: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Telemetry {
    pub values: Values,
    pub timestamp_us: u64,
    pub sender: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct GroupSample {
    pub values: Values,
    /// The sample's own timestamp. 0 if the group was never heard from.
    pub timestamp_us: u64,
    pub source: Source,
}

#[derive(Debug, Clone)]
pub struct Observation<F = VideoFrameData> {
    pub view: String,
    /// Pass this as `in_reply_to` when answering with an action.
    pub timestamp_us: u64,
    pub groups: HashMap<String, GroupSample>,
    pub frames: HashMap<String, F>,
}

/// `data` is packed RGB24 (`W*H*3` bytes).
#[derive(Debug, Clone)]
pub struct VideoFrameData {
    pub width: u32,
    pub height: u32,
    pub data: Bytes,
    pub timestamp_us: u64,
    pub source: Source,
}

/// Every operator publishes its actions either way; this only decides which tracks this peer
/// subscribes to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ActionSubscription {
    #[default]
    None,
    /// What the robot executes.
    Active,
    /// Includes the actions the robot ignores (`Action::active == false`).
    All,
}

impl ActionSubscription {
    /// Whether an action from an operator that is or is not the active one is wanted.
    pub fn includes(self, active: bool) -> bool {
        match self {
            ActionSubscription::None => false,
            ActionSubscription::Active => active,
            ActionSubscription::All => true,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum TimeSyncSource {
    #[default]
    Portal,
    /// Trust the host clock (PTP, GPS). The exchange still runs, so drift shows in
    /// `metrics().time_sync.measured_offset_us`.
    System,
}

#[derive(Debug, Clone, Default)]
pub struct Options {
    /// Every peer needs the same one.
    pub e2ee_key: Option<Vec<u8>>,
    pub time_sync_source: TimeSyncSource,
    pub action_subscription: ActionSubscription,
    /// Operator and observer only: stored as this peer's schema, with the RPCs declared in code.
    /// A robot's `meta` is in its yaml.
    pub meta: Meta,
    /// Shifts this peer's raw clock, to test clock sync on one host.
    #[doc(hidden)]
    pub clock_skew_us: i64,
}

impl From<f64> for TypedValue {
    fn from(v: f64) -> Self {
        TypedValue::F64(v)
    }
}
impl From<f32> for TypedValue {
    fn from(v: f32) -> Self {
        TypedValue::F32(v)
    }
}
impl From<i32> for TypedValue {
    fn from(v: i32) -> Self {
        TypedValue::I32(v)
    }
}
impl From<i16> for TypedValue {
    fn from(v: i16) -> Self {
        TypedValue::I16(v)
    }
}
impl From<i8> for TypedValue {
    fn from(v: i8) -> Self {
        TypedValue::I8(v)
    }
}
impl From<u32> for TypedValue {
    fn from(v: u32) -> Self {
        TypedValue::U32(v)
    }
}
impl From<u16> for TypedValue {
    fn from(v: u16) -> Self {
        TypedValue::U16(v)
    }
}
impl From<u8> for TypedValue {
    fn from(v: u8) -> Self {
        TypedValue::U8(v)
    }
}
impl From<bool> for TypedValue {
    fn from(v: bool) -> Self {
        TypedValue::Bool(v)
    }
}
