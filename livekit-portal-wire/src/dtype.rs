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

use crate::WireError;

/// Values travel through the core as `f64` and are cast to the declared
/// dtype only when packed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum DType {
    F64,
    F32,
    I32,
    I16,
    I8,
    U32,
    U16,
    U8,
    Bool,
}

impl DType {
    pub fn name(self) -> &'static str {
        match self {
            DType::F64 => "f64",
            DType::F32 => "f32",
            DType::I32 => "i32",
            DType::I16 => "i16",
            DType::I8 => "i8",
            DType::U32 => "u32",
            DType::U16 => "u16",
            DType::U8 => "u8",
            DType::Bool => "bool",
        }
    }

    pub fn size_bytes(self) -> usize {
        match self {
            DType::F64 => 8,
            DType::F32 | DType::I32 | DType::U32 => 4,
            DType::I16 | DType::U16 => 2,
            DType::I8 | DType::U8 | DType::Bool => 1,
        }
    }

    /// Returns `true` when the value did not fit: an integer saturated (`as` saturates, and
    /// maps `NaN` to 0), `Bool` got `NaN` (written as 0), or a finite value overflowed `F32`.
    /// A float keeps `NaN`.
    pub fn encode(self, v: f64, out: &mut Vec<u8>) -> bool {
        match self {
            DType::F64 => out.extend_from_slice(&v.to_le_bytes()),
            DType::F32 => out.extend_from_slice(&(v as f32).to_le_bytes()),
            DType::I32 => out.extend_from_slice(&(v as i32).to_le_bytes()),
            DType::I16 => out.extend_from_slice(&(v as i16).to_le_bytes()),
            DType::I8 => out.extend_from_slice(&(v as i8).to_le_bytes()),
            DType::U32 => out.extend_from_slice(&(v as u32).to_le_bytes()),
            DType::U16 => out.extend_from_slice(&(v as u16).to_le_bytes()),
            DType::U8 => out.push(v as u8),
            DType::Bool => out.push(u8::from(v != 0.0 && !v.is_nan())),
        }
        let outside = |min: f64, max: f64| v.is_nan() || v < min || v > max;
        match self {
            DType::F64 => false,
            DType::F32 => v.is_finite() && !(v as f32).is_finite(),
            DType::I32 => outside(i32::MIN.into(), i32::MAX.into()),
            DType::I16 => outside(i16::MIN.into(), i16::MAX.into()),
            DType::I8 => outside(i8::MIN.into(), i8::MAX.into()),
            DType::U32 => outside(0.0, u32::MAX.into()),
            DType::U16 => outside(0.0, u16::MAX.into()),
            DType::U8 => outside(0.0, u8::MAX.into()),
            DType::Bool => v.is_nan(),
        }
    }

    /// `bytes` holds the value in its first `size_bytes()`; the rest is ignored. A bool is
    /// refused unless 0 or 1.
    pub fn decode(self, bytes: [u8; 8]) -> Result<f64, WireError> {
        let [a, b, c, d, ..] = bytes;
        Ok(match self {
            DType::F64 => f64::from_le_bytes(bytes),
            DType::F32 => f32::from_le_bytes([a, b, c, d]).into(),
            DType::I32 => i32::from_le_bytes([a, b, c, d]).into(),
            DType::I16 => i16::from_le_bytes([a, b]).into(),
            DType::I8 => i8::from_le_bytes([a]).into(),
            DType::U32 => u32::from_le_bytes([a, b, c, d]).into(),
            DType::U16 => u16::from_le_bytes([a, b]).into(),
            DType::U8 => a.into(),
            DType::Bool => match a {
                0 | 1 => a.into(),
                _ => return Err(WireError::Bool(a)),
            },
        })
    }
}
