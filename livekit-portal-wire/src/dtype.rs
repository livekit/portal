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

    /// Returns `true` when the value did not fit: an integer saturated (`as` saturates, and
    /// maps `NaN` to 0), `Bool` got `NaN`, or a finite value overflowed `F32`.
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

    pub fn decode(self, buf: &[u8]) -> Result<f64, WireError> {
        fn head<const N: usize>(buf: &[u8]) -> Result<[u8; N], WireError> {
            buf.first_chunk().copied().ok_or(WireError::Length { expected: N, got: buf.len() })
        }
        Ok(match self {
            DType::F64 => f64::from_le_bytes(head(buf)?),
            DType::F32 => f32::from_le_bytes(head(buf)?).into(),
            DType::I32 => i32::from_le_bytes(head(buf)?).into(),
            DType::I16 => i16::from_le_bytes(head(buf)?).into(),
            DType::I8 => i8::from_le_bytes(head(buf)?).into(),
            DType::U32 => u32::from_le_bytes(head(buf)?).into(),
            DType::U16 => u16::from_le_bytes(head(buf)?).into(),
            DType::U8 => u8::from_le_bytes(head(buf)?).into(),
            DType::Bool => f64::from(head::<1>(buf)?[0] != 0),
        })
    }
}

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
            (DType::U8, -0.5, (0.0, true)),
            (DType::I8, 127.5, (127.0, true)),
            (DType::I16, f64::NAN, (0.0, true)),
            (DType::U32, f64::INFINITY, (4_294_967_295.0, true)),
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
