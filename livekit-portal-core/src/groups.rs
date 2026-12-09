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

use livekit_portal_wire::encoding::payload_len;
use livekit_portal_wire::{
    ActionSample, DType, Field, Group, GroupKind, GroupValues, TELEMETRY_TRACK, decode_action,
    decode_group, encode_action, encode_group, track_name,
};

use crate::error::{PortalError, PortalResult};
use crate::sync::{min_gap_us, too_soon};
use crate::types::{TypedValue, Values};

const CLAMP_WARN_INTERVAL_US: u64 = 5_000_000;

pub struct Pack<'a> {
    pub values: &'a Values,
    /// Every value must belong to this group.
    pub only: Option<&'a str>,
    pub timestamp_us: u64,
    /// The observation an action answers. `None` for state.
    pub in_reply_to_ts_us: Option<u64>,
}

#[derive(Debug)]
pub struct Packed<'a> {
    pub group: &'a str,
    pub track: &'a str,
    pub fields: &'a [Field],
    pub payload: Vec<u8>,
    /// What went on the wire, after clamping.
    pub values: Vec<f64>,
}

#[derive(Default)]
struct Slot {
    name: String,
    track: String,
    fields: Vec<Field>,
    min_gap_us: u64,
    last_sent_us: Option<u64>,
    last_clamp_warn_us: Option<u64>,
}

pub struct GroupSender {
    slots: Vec<Slot>,
    /// `(slot, position in the group)`.
    by_field: HashMap<String, (usize, usize)>,
    actions: bool,
}

impl GroupSender {
    pub fn new(kind: GroupKind, groups: &[Group]) -> Self {
        let slots = groups.iter().map(|g| Slot {
            name: g.name.clone(),
            track: track_name(kind, &g.name),
            fields: g.fields.clone(),
            min_gap_us: min_gap_us(g.period_us()),
            ..Slot::default()
        });
        Self::from_slots(slots.collect(), kind == GroupKind::Action)
    }

    /// Never thinned.
    pub fn telemetry(fields: &[Field]) -> Self {
        let slot = Slot {
            name: "telemetry".to_string(),
            track: TELEMETRY_TRACK.to_string(),
            fields: fields.to_vec(),
            ..Slot::default()
        };
        Self::from_slots(vec![slot], false)
    }

    fn from_slots(slots: Vec<Slot>, actions: bool) -> Self {
        let by_field = slots
            .iter()
            .enumerate()
            .flat_map(|(s, slot)| {
                slot.fields.iter().enumerate().map(move |(f, field)| (field.name.clone(), (s, f)))
            })
            .collect();
        Self { slots, by_field, actions }
    }

    pub fn pack(&mut self, input: Pack<'_>) -> PortalResult<Vec<Packed<'_>>> {
        let Pack { values, only, timestamp_us, in_reply_to_ts_us } = input;
        let only = only
            .map(|name| {
                let unknown = || PortalError::UnknownGroup { name: name.to_string() };
                self.slots.iter().position(|s| s.name == name).ok_or_else(unknown)
            })
            .transpose()?;
        let mut staged: Vec<Option<Vec<Option<f64>>>> = vec![None; self.slots.len()];
        for (name, value) in values {
            let unknown = || PortalError::UnknownField { name: name.clone() };
            let &(s, f) = self.by_field.get(name).ok_or_else(unknown)?;
            if only.is_some_and(|only| only != s) {
                return Err(unknown());
            }
            let field = &self.slots[s].fields[f];
            if !fits(*value, field.dtype) {
                return Err(PortalError::DtypeMismatch {
                    field: name.clone(),
                    expected: field.dtype,
                    got: describe(*value),
                });
            }
            let row = staged[s].get_or_insert_with(|| vec![None; self.slots[s].fields.len()]);
            row[f] = Some(value.as_f64());
        }

        // Every group checked before any is sent.
        let rows = staged
            .into_iter()
            .zip(&self.slots)
            .map(|(row, slot)| {
                let Some(row) = row else {
                    return Ok(None);
                };
                let missing: Vec<String> = slot
                    .fields
                    .iter()
                    .zip(&row)
                    .filter(|(_, v)| v.is_none())
                    .map(|(f, _)| f.name.clone())
                    .collect();
                if !missing.is_empty() {
                    let group = slot.name.clone();
                    return Err(PortalError::MissingFields { group, fields: missing });
                }
                Ok(Some(row.into_iter().flatten().collect::<Vec<f64>>()))
            })
            .collect::<PortalResult<Vec<_>>>()?;

        let actions = self.actions;
        let mut packed = Vec::new();
        for (slot, row) in self.slots.iter_mut().zip(rows) {
            let Some(row) = row else {
                continue;
            };
            // An answer is spaced by the observation it answers, so one answer per observation
            // goes out however unevenly the answers are sent.
            let spaced_us = in_reply_to_ts_us.unwrap_or(timestamp_us);
            if too_soon(slot.last_sent_us, slot.min_gap_us, spaced_us) {
                continue;
            }
            slot.last_sent_us = Some(spaced_us);
            let mut payload = Vec::with_capacity(8 + payload_len(&slot.fields));
            let (fields, values) = (&slot.fields[..], &row[..]);
            let clamped = match actions {
                true => {
                    encode_action(ActionSample { fields, in_reply_to_ts_us, values }, &mut payload)
                }
                false => encode_group(GroupValues { fields, values }, &mut payload),
            }
            .expect("a row has one value per field");
            let values = if clamped.is_empty() {
                row
            } else {
                slot.warn_clamped(&clamped, timestamp_us);
                let decoded = match actions {
                    true => decode_action(&slot.fields, &payload).map(|(_, values)| values),
                    false => decode_group(&slot.fields, &payload),
                };
                decoded.unwrap_or(row)
            };
            let slot: &Slot = slot;
            let (group, track, fields) = (&slot.name, &slot.track, &slot.fields);
            packed.push(Packed { group, track, fields, payload, values });
        }
        Ok(packed)
    }
}

impl Slot {
    fn warn_clamped(&mut self, clamped: &[usize], now_us: u64) {
        let due = self
            .last_clamp_warn_us
            .is_none_or(|at| now_us >= at.saturating_add(CLAMP_WARN_INTERVAL_US));
        if !due {
            return;
        }
        self.last_clamp_warn_us = Some(now_us);
        let names: Vec<&str> = clamped.iter().map(|i| self.fields[*i].name.as_str()).collect();
        log::warn!(
            "[saturated] group '{}': values out of range for their dtype were clamped: {}",
            self.name,
            names.join(", ")
        );
    }
}

/// Its own dtype, or an `f64` for a numeric field, whole for an integer one. An `f64` is let in so
/// that a value too large is clamped and reported here, not hidden by the caller's cast.
fn fits(value: TypedValue, dtype: DType) -> bool {
    match value {
        _ if value.dtype() == dtype => true,
        TypedValue::F64(v) => match dtype {
            DType::Bool => false,
            DType::F64 | DType::F32 => true,
            // NaN and infinity have no whole value either.
            _ => v.fract() == 0.0,
        },
        _ => false,
    }
}

fn describe(value: TypedValue) -> String {
    match value {
        TypedValue::F64(v) => v.to_string(),
        TypedValue::Bool(v) => v.to_string(),
        _ => format!("{} ({})", value.as_f64(), value.dtype().name()),
    }
}

#[cfg(test)]
mod tests {
    use livekit_portal_wire::RobotSchema;

    use super::*;
    use crate::types::TypedValue;

    const YAML: &str = "version: 2\n\
        state:\n  \
          - { group: arm, rate: 30, fields: [{ name: j1, dtype: f32 }, { name: j2, dtype: f32 }] }\n  \
          - { group: base, rate: 10, fields: [{ name: vx, dtype: u8 }] }\n";

    fn sender() -> (GroupSender, RobotSchema) {
        let schema = RobotSchema::parse(YAML).unwrap();
        (GroupSender::new(GroupKind::State, &schema.state), schema)
    }

    fn values(pairs: &[(&str, TypedValue)]) -> Values {
        pairs.iter().map(|(k, v)| (k.to_string(), *v)).collect()
    }

    fn pack(
        sender: &mut GroupSender,
        values: &Values,
        timestamp_us: u64,
    ) -> PortalResult<Vec<(String, Vec<u8>)>> {
        let pack = Pack { values, only: None, timestamp_us, in_reply_to_ts_us: None };
        let packed = sender.pack(pack)?;
        Ok(packed.into_iter().map(|p| (p.group.to_string(), p.payload)).collect())
    }

    #[test]
    fn a_flat_map_is_split_into_its_groups() {
        let (mut sender, schema) = sender();
        let all = values(&[("j1", 0.5f32.into()), ("j2", 1.5f32.into()), ("vx", 7u8.into())]);
        let packed = pack(&mut sender, &all, 1_000_000).unwrap();
        assert_eq!(packed.iter().map(|p| p.0.as_str()).collect::<Vec<_>>(), ["arm", "base"]);
        assert_eq!(decode_group(&schema.state[0].fields, &packed[0].1).unwrap(), [0.5, 1.5]);
        assert_eq!(packed[1].1, [7]);

        let arm_only = values(&[("j1", 0.5f32.into()), ("j2", 1.5f32.into())]);
        let packed = pack(&mut sender, &arm_only, 2_000_000).unwrap();
        assert_eq!(packed.len(), 1);
    }

    #[test]
    fn each_group_is_thinned_to_its_rate() {
        let (mut sender, _) = sender();
        let all = values(&[("j1", 0.0f32.into()), ("j2", 0.0f32.into()), ("vx", 0u8.into())]);
        let sent: Vec<usize> = (0..10)
            .map(|i| pack(&mut sender, &all, 1_000_000 + i * 10_000).unwrap().len())
            .collect();
        assert_eq!(sent, [2, 0, 0, 1, 0, 0, 1, 0, 1, 1]);
    }

    #[test]
    fn a_clock_that_steps_back_does_not_silence_a_group() {
        let (mut sender, _) = sender();
        let base = values(&[("vx", 0u8.into())]);
        assert_eq!(pack(&mut sender, &base, 9_000_000).unwrap().len(), 1);
        // The first sync moves a peer onto the robot's clock, possibly backwards.
        assert_eq!(pack(&mut sender, &base, 1_000_000).unwrap().len(), 1);
        assert_eq!(pack(&mut sender, &base, 1_010_000).unwrap().len(), 0);
    }

    #[test]
    fn bad_input_sends_nothing() {
        let (mut sender, _) = sender();
        let unknown = values(&[("j1", 0.0f32.into()), ("j2", 0.0f32.into()), ("nope", 0u8.into())]);
        assert!(
            matches!(pack(&mut sender, &unknown, 1), Err(PortalError::UnknownField { name }) if name == "nope")
        );
        let partial = values(&[("j1", 0.0f32.into()), ("vx", 0u8.into())]);
        assert!(matches!(
            pack(&mut sender, &partial, 1),
            Err(PortalError::MissingFields { group, fields }) if group == "arm" && fields == ["j2"]
        ));
        let wrong = values(&[("vx", 0.0f32.into())]);
        assert!(matches!(pack(&mut sender, &wrong, 1), Err(PortalError::DtypeMismatch { .. })));
        let ok = values(&[("vx", 1u8.into())]);
        assert_eq!(pack(&mut sender, &ok, 1).unwrap().len(), 1);
    }

    #[test]
    fn an_f64_is_clamped_into_any_numeric_field() {
        let (mut sender, _) = sender();
        let untyped = values(&[("vx", 300.0f64.into())]);
        assert_eq!(pack(&mut sender, &untyped, 1).unwrap()[0].1, [255]);
    }

    #[test]
    fn an_f64_goes_into_a_numeric_field_whole_into_an_integer_one() {
        let (mut sender, _) = sender();
        let mismatch = |sender: &mut GroupSender, name: &str, value: TypedValue| match pack(
            sender,
            &values(&[(name, value)]),
            1,
        ) {
            Err(PortalError::DtypeMismatch { got, .. }) => got,
            other => panic!("{other:?}"),
        };
        assert_eq!(mismatch(&mut sender, "vx", 0.5f64.into()), "0.5");
        assert_eq!(mismatch(&mut sender, "vx", true.into()), "true");
        assert_eq!(mismatch(&mut sender, "j1", 2u8.into()), "2 (u8)");
        assert_eq!(pack(&mut sender, &values(&[("vx", 7.0f64.into())]), 1).unwrap().len(), 1);

        let fields = RobotSchema::parse("version: 2\nstate:\n  - { name: on, dtype: bool }\n")
            .unwrap()
            .state[0]
            .fields
            .clone();
        let mut sender = GroupSender::telemetry(&fields);
        assert_eq!(mismatch(&mut sender, "on", 1.0f64.into()), "1");
        assert_eq!(pack(&mut sender, &values(&[("on", true.into())]), 1).unwrap().len(), 1);
    }

    #[test]
    fn a_clamp_is_reported_at_most_once_per_interval() {
        let (mut sender, _) = sender();
        let untyped = values(&[("vx", 300.0f64.into())]);
        let warned_at = |sender: &mut GroupSender, at| {
            pack(sender, &untyped, at).unwrap();
            sender.slots[1].last_clamp_warn_us
        };
        assert_eq!(warned_at(&mut sender, 1_000_000), Some(1_000_000));
        assert_eq!(warned_at(&mut sender, 2_000_000), Some(1_000_000));
        let later = 1_000_000 + CLAMP_WARN_INTERVAL_US;
        assert_eq!(warned_at(&mut sender, later), Some(later));
    }

    #[test]
    fn clamping_at_the_end_of_time_does_not_overflow() {
        let schema = RobotSchema::parse(YAML).unwrap();
        let mut sender = GroupSender::telemetry(&schema.state[1].fields);
        let untyped = values(&[("vx", 300.0f64.into())]);
        for _ in 0..2 {
            assert_eq!(pack(&mut sender, &untyped, u64::MAX).unwrap().len(), 1);
        }
    }

    #[test]
    fn a_single_group_can_be_named() {
        let (mut sender, _) = sender();
        let base = values(&[("vx", 1u8.into())]);
        let only = |sender: &mut GroupSender, values: &Values, only| {
            let pack = Pack { values, only: Some(only), timestamp_us: 1, in_reply_to_ts_us: None };
            sender.pack(pack).map(|packed| packed.len())
        };
        assert_eq!(only(&mut sender, &base, "base").unwrap(), 1);
        assert!(matches!(only(&mut sender, &base, "arm"), Err(PortalError::UnknownField { .. })));
        assert!(matches!(only(&mut sender, &base, "leg"), Err(PortalError::UnknownGroup { .. })));
    }

    #[test]
    fn actions_carry_what_they_answer() {
        let schema = RobotSchema::parse(YAML).unwrap();
        let mut sender = GroupSender::new(GroupKind::Action, &schema.state);
        let mut answer = |vx: TypedValue, in_reply_to_ts_us| {
            let base = values(&[("vx", vx)]);
            let pack = Pack { values: &base, only: None, timestamp_us: 5, in_reply_to_ts_us };
            let packed = sender.pack(pack).unwrap().remove(0);
            assert_eq!(packed.track, "portal.action.base");
            (packed.payload, packed.values)
        };
        let (payload, _) = answer(9u8.into(), Some(42));
        let fields = &schema.state[1].fields;
        assert_eq!(decode_action(fields, &payload).unwrap(), (Some(42), vec![9.0]));
        let (payload, values) = answer(300.0f64.into(), Some(1_000_000));
        assert_eq!(values, [255.0]);
        assert_eq!(decode_action(fields, &payload).unwrap(), (Some(1_000_000), vec![255.0]));
    }

    #[test]
    fn telemetry_is_never_thinned() {
        let schema = RobotSchema::parse(YAML).unwrap();
        let mut sender = GroupSender::telemetry(&schema.state[1].fields);
        let v = values(&[("vx", 1u8.into())]);
        assert_eq!(pack(&mut sender, &v, 10).unwrap().len(), 1);
        assert_eq!(pack(&mut sender, &v, 11).unwrap().len(), 1);
    }

    #[test]
    fn an_answer_is_spaced_by_the_observation_it_answers() {
        let mut sender =
            GroupSender::new(GroupKind::Action, &RobotSchema::parse(YAML).unwrap().state);
        let arm = values(&[("j1", 0.5f32.into()), ("j2", 1.5f32.into())]);
        let mut answer = |sent_us: u64, observed_us: Option<u64>| {
            let input = Pack {
                values: &arm,
                only: None,
                timestamp_us: sent_us,
                in_reply_to_ts_us: observed_us,
            };
            sender.pack(input).unwrap().len()
        };
        assert_eq!(answer(1_000_000, Some(900_000)), 1);
        assert_eq!(answer(1_001_000, Some(933_333)), 1);
        assert_eq!(answer(1_050_000, Some(933_333)), 0);
        assert_eq!(answer(2_000_000, None), 1);
        assert_eq!(answer(2_001_000, None), 0);
        assert_eq!(answer(2_034_000, None), 1);
    }
}
