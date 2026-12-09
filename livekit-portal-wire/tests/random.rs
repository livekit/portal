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

//! Random groups of fields and values, edge cases weighted in.

use livekit_portal_wire::schema::Field;
use livekit_portal_wire::{
    ActionSample, DType, GroupValues, decode_action, decode_group, encode_action, encode_group,
};

const DTYPES: [DType; 9] = [
    DType::F64,
    DType::F32,
    DType::I32,
    DType::I16,
    DType::I8,
    DType::U32,
    DType::U16,
    DType::U8,
    DType::Bool,
];

/// xorshift64*: deterministic, so a failing seed replays.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }

    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }

    fn value(&mut self) -> f64 {
        const EDGES: [f64; 16] = [
            0.0,
            -0.0,
            1.0,
            -1.0,
            0.5,
            -0.5,
            f64::NAN,
            f64::INFINITY,
            f64::NEG_INFINITY,
            f64::MAX,
            f64::MIN,
            f64::MIN_POSITIVE,
            f32::MAX as f64,
            u32::MAX as f64 + 1.0,
            i32::MIN as f64 - 1.0,
            255.5,
        ];
        match self.below(3) {
            0 => EDGES[self.below(EDGES.len() as u64) as usize],
            1 => self.below(1 << 20) as f64 - (1 << 19) as f64,
            _ => f64::from_bits(self.next()),
        }
    }
}

/// What a value reads back as: Rust's saturating `as`, with `NaN` as 0, and a bool as 0 or 1.
fn expected(dtype: DType, v: f64) -> f64 {
    match dtype {
        DType::F64 => v,
        DType::F32 => (v as f32).into(),
        DType::I32 => (v as i32).into(),
        DType::I16 => (v as i16).into(),
        DType::I8 => (v as i8).into(),
        DType::U32 => (v as u32).into(),
        DType::U16 => (v as u16).into(),
        DType::U8 => (v as u8).into(),
        DType::Bool => f64::from(u8::from(v != 0.0 && !v.is_nan())),
    }
}

fn low(dtype: DType) -> f64 {
    expected(dtype, f64::NEG_INFINITY)
}

fn high(dtype: DType) -> f64 {
    expected(dtype, f64::INFINITY)
}

fn same(a: f64, b: f64) -> bool {
    a == b || (a.is_nan() && b.is_nan())
}

#[test]
fn random_groups_read_back_as_written() {
    for seed in 1..20_000u64 {
        let mut rng = Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1);
        let fields: Vec<Field> = (0..1 + rng.below(12))
            .map(|i| Field {
                name: format!("f{i}"),
                dtype: DTYPES[rng.below(DTYPES.len() as u64) as usize],
                meta: Default::default(),
            })
            .collect();
        let values: Vec<f64> = fields.iter().map(|_| rng.value()).collect();
        let in_reply_to_ts_us = (rng.below(2) == 0).then(|| 1 + rng.below(u64::MAX - 1));

        let mut group = Vec::new();
        let written = GroupValues { fields: &fields, values: &values };
        let clamped = encode_group(written, &mut group).unwrap();
        let decoded = decode_group(&fields, &group).unwrap();
        for (i, ((field, v), d)) in fields.iter().zip(&values).zip(&decoded).enumerate() {
            let want = expected(field.dtype, *v);
            assert!(
                same(*d, want),
                "seed {seed}: {:?} {v} read back as {d}, not {want}",
                field.dtype
            );
            // Clamping is reported exactly when the value did not fit.
            let did_not_fit = match field.dtype {
                DType::F64 => false,
                DType::F32 => v.is_finite() && d.is_infinite(),
                DType::Bool => v.is_nan(),
                // Outside the type's range, even by a fraction: -0.5 into u8 is reported.
                _ => v.is_nan() || *v < low(field.dtype) || *v > high(field.dtype),
            };
            assert_eq!(clamped.contains(&i), did_not_fit, "seed {seed}: {:?} {v}", field.dtype);
        }
        // Reading back and writing again gives the same bytes.
        let mut again = Vec::new();
        encode_group(GroupValues { fields: &fields, values: &decoded }, &mut again).unwrap();
        assert_eq!(again, group, "seed {seed}: not stable");

        let mut action = Vec::new();
        let sample = ActionSample { fields: &fields, in_reply_to_ts_us, values: &values };
        encode_action(sample, &mut action).unwrap();
        let (reply, read) = decode_action(&fields, &action).unwrap();
        assert_eq!(reply, in_reply_to_ts_us, "seed {seed}");
        assert!(read.iter().zip(&decoded).all(|(a, b)| same(*a, *b)), "seed {seed}");

        // Bytes of the right length decode unless a bool is neither 0 nor 1; any other length
        // is refused.
        let noise: Vec<u8> = (0..group.len()).map(|_| (rng.next() % 3) as u8).collect();
        let mut at = 0;
        let bools_ok = fields.iter().all(|field| {
            let byte = noise[at];
            at += field.dtype.size_bytes();
            field.dtype != DType::Bool || byte <= 1
        });
        assert_eq!(decode_group(&fields, &noise).is_ok(), bools_ok, "seed {seed}");
        let cut = rng.below(group.len() as u64 + 8) as usize;
        let resized: Vec<u8> = (0..cut).map(|_| rng.next() as u8 & 1).collect();
        assert_eq!(decode_group(&fields, &resized).is_ok(), cut == group.len(), "seed {seed}");
        assert!(
            decode_action(&fields, &resized).is_ok() == (cut == group.len() + 8),
            "seed {seed}"
        );
    }
}
