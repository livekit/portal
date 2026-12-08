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
    /// Matches the `TypedValue` variant, so `DtypeMismatch` names the declared
    /// type the way it names the value sent.
    pub fn variant_name(self) -> &'static str {
        match self {
            DType::F64 => "F64",
            DType::F32 => "F32",
            DType::I32 => "I32",
            DType::I16 => "I16",
            DType::I8 => "I8",
            DType::U32 => "U32",
            DType::U16 => "U16",
            DType::U8 => "U8",
            DType::Bool => "Bool",
        }
    }

    /// Spelling in the yaml.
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

    /// Returns `true` when the value did not fit: an integer saturated, `Bool`
    /// got `NaN`, or a finite value overflowed `F32`.
    pub fn encode(self, v: f64, out: &mut Vec<u8>) -> bool {
        match self {
            DType::F64 => {
                out.extend_from_slice(&v.to_le_bytes());
                false
            }
            DType::F32 => {
                let f = v as f32;
                out.extend_from_slice(&f.to_le_bytes());
                v.is_finite() && !f.is_finite()
            }
            DType::I32 => {
                let (x, sat) = saturate_i32(v);
                out.extend_from_slice(&x.to_le_bytes());
                sat
            }
            DType::I16 => {
                let (x, sat) = saturate_i16(v);
                out.extend_from_slice(&x.to_le_bytes());
                sat
            }
            DType::I8 => {
                let (x, sat) = saturate_i8(v);
                out.extend_from_slice(&x.to_le_bytes());
                sat
            }
            DType::U32 => {
                let (x, sat) = saturate_u32(v);
                out.extend_from_slice(&x.to_le_bytes());
                sat
            }
            DType::U16 => {
                let (x, sat) = saturate_u16(v);
                out.extend_from_slice(&x.to_le_bytes());
                sat
            }
            DType::U8 => {
                let (x, sat) = saturate_u8(v);
                out.extend_from_slice(&x.to_le_bytes());
                sat
            }
            DType::Bool => {
                let saturated = v.is_nan();
                out.push(if v != 0.0 && !v.is_nan() { 1 } else { 0 });
                saturated
            }
        }
    }

    pub fn decode(self, buf: &[u8]) -> Result<f64, WireError> {
        let need = self.size_bytes();
        if buf.len() < need {
            return Err(WireError::Length { expected: need, got: buf.len() });
        }
        fn head<const N: usize>(buf: &[u8], expected: usize) -> Result<[u8; N], WireError> {
            buf.first_chunk().copied().ok_or(WireError::Length { expected, got: buf.len() })
        }
        Ok(match self {
            DType::F64 => f64::from_le_bytes(head(buf, need)?),
            DType::F32 => f32::from_le_bytes(head(buf, need)?) as f64,
            DType::I32 => i32::from_le_bytes(head(buf, need)?) as f64,
            DType::I16 => i16::from_le_bytes(head(buf, need)?) as f64,
            DType::I8 => i8::from_le_bytes(head(buf, need)?) as f64,
            DType::U32 => u32::from_le_bytes(head(buf, need)?) as f64,
            DType::U16 => u16::from_le_bytes(head(buf, need)?) as f64,
            DType::U8 => u8::from_le_bytes(head(buf, need)?) as f64,
            DType::Bool => {
                if buf[0] == 0 {
                    0.0
                } else {
                    1.0
                }
            }
        })
    }
}

/// `NaN` maps to 0 and counts as saturated; exactly `MIN` or `MAX` does not.
macro_rules! saturate_signed {
    ($name:ident, $t:ty) => {
        fn $name(v: f64) -> ($t, bool) {
            if v.is_nan() {
                (0, true)
            } else if v > <$t>::MAX as f64 {
                (<$t>::MAX, true)
            } else if v < <$t>::MIN as f64 {
                (<$t>::MIN, true)
            } else {
                (v as $t, false)
            }
        }
    };
}

macro_rules! saturate_unsigned {
    ($name:ident, $t:ty) => {
        fn $name(v: f64) -> ($t, bool) {
            if v.is_nan() {
                (0, true)
            } else if v < 0.0 {
                (0, true)
            } else if v > <$t>::MAX as f64 {
                (<$t>::MAX, true)
            } else {
                (v as $t, false)
            }
        }
    };
}

saturate_signed!(saturate_i32, i32);
saturate_signed!(saturate_i16, i16);
saturate_signed!(saturate_i8, i8);
saturate_unsigned!(saturate_u32, u32);
saturate_unsigned!(saturate_u16, u16);
saturate_unsigned!(saturate_u8, u8);

#[cfg(test)]
mod tests {
    use super::*;

    fn encode_decode(dtype: DType, v: f64) -> (f64, bool) {
        let mut buf = Vec::new();
        let saturated = dtype.encode(v, &mut buf);
        assert_eq!(buf.len(), dtype.size_bytes());
        (dtype.decode(&buf).unwrap(), saturated)
    }

    #[test]
    fn f64_roundtrip() {
        let (v, sat) = encode_decode(DType::F64, std::f64::consts::PI);
        assert_eq!(v, std::f64::consts::PI);
        assert!(!sat);
    }

    #[test]
    fn f32_reports_overflow() {
        let (v, sat) = encode_decode(DType::F32, 1.5);
        assert_eq!(v, 1.5);
        assert!(!sat);
        let (v, sat) = encode_decode(DType::F32, 1e40);
        assert!(v.is_infinite());
        assert!(sat, "f32 overflow must be reported as saturation");
    }

    #[test]
    fn ints_saturate_past_their_range_and_only_then() {
        for (dtype, input, want) in [
            (DType::I8, 500.0, (127.0, true)),
            (DType::I8, -500.0, (-128.0, true)),
            (DType::U8, -5.0, (0.0, true)),
            (DType::U8, 1000.0, (255.0, true)),
            (DType::I8, 42.0, (42.0, false)),
            (DType::I8, 127.0, (127.0, false)),
            (DType::I8, -128.0, (-128.0, false)),
            (DType::U16, 65535.0, (65535.0, false)),
            (DType::U8, 0.0, (0.0, false)),
        ] {
            assert_eq!(encode_decode(dtype, input), want, "{dtype:?} {input}");
        }
    }

    #[test]
    fn bool_maps_zero_and_nonzero() {
        assert_eq!(encode_decode(DType::Bool, 0.0), (0.0, false));
        assert_eq!(encode_decode(DType::Bool, 1.0), (1.0, false));
        assert_eq!(encode_decode(DType::Bool, -3.2), (1.0, false));
        let (v, sat) = encode_decode(DType::Bool, f64::NAN);
        assert_eq!(v, 0.0);
        assert!(sat, "NaN into Bool must be reported as saturation");
    }

    #[test]
    fn decode_buffer_too_short() {
        let buf = [0u8; 3];
        assert!(DType::F64.decode(&buf).is_err());
    }
}
