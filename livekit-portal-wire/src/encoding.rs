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

//! A payload has no header: field values, little-endian, in yaml order. An
//! action is prefixed with the timestamp it answers as a `u64`, 0 for none.
//! The sample's own timestamp travels in the frame's `user_timestamp`.

use crate::WireError;
use crate::schema::Field;

const IN_REPLY_TO_LEN: usize = 8;

pub fn payload_len(fields: &[Field]) -> usize {
    fields.iter().map(|f| f.dtype.size_bytes()).sum()
}

/// One value per field, in field order.
pub struct GroupValues<'a> {
    pub fields: &'a [Field],
    pub values: &'a [f64],
}

/// Returns the indices of the fields that were clamped.
pub fn encode_group(group: GroupValues<'_>, out: &mut Vec<u8>) -> Result<Vec<usize>, WireError> {
    let GroupValues { fields, values } = group;
    if fields.len() != values.len() {
        return Err(WireError::ValueCount { expected: fields.len(), got: values.len() });
    }
    out.reserve(payload_len(fields));
    let mut clamped = Vec::new();
    for (i, (field, value)) in fields.iter().zip(values).enumerate() {
        if field.dtype.encode(*value, out) {
            clamped.push(i);
        }
    }
    Ok(clamped)
}

pub fn decode_group(fields: &[Field], payload: &[u8]) -> Result<Vec<f64>, WireError> {
    let expected = payload_len(fields);
    if payload.len() != expected {
        return Err(WireError::Length { expected, got: payload.len() });
    }
    let mut values = Vec::with_capacity(fields.len());
    let mut rest = payload;
    for field in fields {
        let (head, tail) = rest.split_at(field.dtype.size_bytes());
        let mut bytes = [0; 8];
        bytes[..head.len()].copy_from_slice(head);
        values.push(field.dtype.decode(bytes)?);
        rest = tail;
    }
    Ok(values)
}

pub struct ActionSample<'a> {
    pub fields: &'a [Field],
    pub in_reply_to_ts_us: Option<u64>,
    pub values: &'a [f64],
}

pub fn encode_action(sample: ActionSample<'_>, out: &mut Vec<u8>) -> Result<Vec<usize>, WireError> {
    let ActionSample { fields, in_reply_to_ts_us, values } = sample;
    if fields.len() != values.len() {
        return Err(WireError::ValueCount { expected: fields.len(), got: values.len() });
    }
    out.extend_from_slice(&in_reply_to_ts_us.unwrap_or(0).to_le_bytes());
    encode_group(GroupValues { fields, values }, out)
}

/// The timestamp it answers, and its values.
pub fn decode_action(
    fields: &[Field],
    payload: &[u8],
) -> Result<(Option<u64>, Vec<f64>), WireError> {
    let Some((prefix, rest)) = payload.split_first_chunk::<IN_REPLY_TO_LEN>() else {
        let expected = IN_REPLY_TO_LEN + payload_len(fields);
        return Err(WireError::Length { expected, got: payload.len() });
    };
    let values = decode_group(fields, rest).map_err(|e| match e {
        WireError::Length { expected, got } => {
            WireError::Length { expected: expected + IN_REPLY_TO_LEN, got: got + IN_REPLY_TO_LEN }
        }
        other => other,
    })?;
    let in_reply_to = u64::from_le_bytes(*prefix);
    Ok(((in_reply_to != 0).then_some(in_reply_to), values))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dtype::DType;

    fn fields(dtypes: &[DType]) -> Vec<Field> {
        dtypes
            .iter()
            .enumerate()
            .map(|(i, dtype)| Field {
                name: format!("f{i}"),
                dtype: *dtype,
                meta: Default::default(),
            })
            .collect()
    }

    #[test]
    fn group_is_just_its_values() {
        let fields = fields(&[DType::F32, DType::Bool, DType::I16]);
        let mut out = Vec::new();
        let values = [1.5, 1.0, -2.0];
        let clamped = encode_group(GroupValues { fields: &fields, values: &values }, &mut out);
        assert_eq!(clamped, Ok(vec![]));
        assert_eq!(out, [0x00, 0x00, 0xc0, 0x3f, 0x01, 0xfe, 0xff]);
        assert_eq!(decode_group(&fields, &out).unwrap(), [1.5, 1.0, -2.0]);
    }

    #[test]
    fn values_must_match_the_fields() {
        let fields = fields(&[DType::U8, DType::U8]);
        let want = Err(WireError::ValueCount { expected: 2, got: 1 });
        let mut out = Vec::new();
        assert_eq!(encode_group(GroupValues { fields: &fields, values: &[1.0] }, &mut out), want);
        let action = ActionSample { fields: &fields, in_reply_to_ts_us: None, values: &[1.0] };
        assert_eq!(encode_action(action, &mut out), want);
        assert!(out.is_empty());
    }
}
