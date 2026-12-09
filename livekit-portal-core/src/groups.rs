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
    ActionSample, DType, Field, Group, decode_action, decode_group, encode_action, encode_group,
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
    pub in_reply_to_us: Option<u64>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Packed {
    pub group: String,
    pub payload: Vec<u8>,
    /// What went on the wire, after clamping.
    pub values: Vec<f64>,
}

struct Slot {
    name: String,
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
    pub fn new(groups: &[Group]) -> Self {
        let slots = groups.iter().map(|g| (g.name.clone(), g.fields.clone(), g.period_us()));
        Self::from_slots(slots)
    }

    pub fn actions(groups: &[Group]) -> Self {
        Self { actions: true, ..Self::new(groups) }
    }

    pub fn unthinned(name: &str, fields: &[Field]) -> Self {
        Self::from_slots([(name.to_string(), fields.to_vec(), 0)].into_iter())
    }

    fn from_slots(slots: impl Iterator<Item = (String, Vec<Field>, u64)>) -> Self {
        let slots: Vec<Slot> = slots
            .map(|(name, fields, period_us)| Slot {
                name,
                fields,
                min_gap_us: min_gap_us(period_us),
                last_sent_us: None,
                last_clamp_warn_us: None,
            })
            .collect();
        let by_field = slots
            .iter()
            .enumerate()
            .flat_map(|(s, slot)| {
                slot.fields.iter().enumerate().map(move |(f, field)| (field.name.clone(), (s, f)))
            })
            .collect();
        Self { slots, by_field, actions: false }
    }

    pub fn pack(&mut self, input: Pack<'_>) -> PortalResult<Vec<Packed>> {
        let Pack { values, only, timestamp_us, in_reply_to_us } = input;
        let only = match only {
            Some(name) => Some(
                self.slots
                    .iter()
                    .position(|s| s.name == name)
                    .ok_or_else(|| PortalError::UnknownGroup { name: name.to_string() })?,
            ),
            None => None,
        };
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

        let mut rows = Vec::new();
        for (s, row) in staged.into_iter().enumerate() {
            let Some(row) = row else {
                continue;
            };
            let slot = &self.slots[s];
            let missing: Vec<String> = slot
                .fields
                .iter()
                .zip(&row)
                .filter(|(_, v)| v.is_none())
                .map(|(f, _)| f.name.clone())
                .collect();
            if !missing.is_empty() {
                return Err(PortalError::MissingFields {
                    group: slot.name.clone(),
                    fields: missing,
                });
            }
            rows.push((s, row.into_iter().flatten().collect::<Vec<f64>>()));
        }

        let mut packed = Vec::with_capacity(rows.len());
        for (s, row) in rows {
            let slot = &mut self.slots[s];
            // An answer is spaced by the observation it answers, so one answer per observation
            // goes out however unevenly the answers are sent.
            let spaced_us = in_reply_to_us.unwrap_or(timestamp_us);
            if too_soon(slot.last_sent_us, slot.min_gap_us, spaced_us) {
                continue;
            }
            slot.last_sent_us = Some(spaced_us);
            let mut payload = Vec::with_capacity(8 + payload_len(&slot.fields));
            let clamped = match self.actions {
                true => encode_action(
                    ActionSample { fields: &slot.fields, in_reply_to_us, values: &row },
                    &mut payload,
                ),
                false => encode_group(&slot.fields, &row, &mut payload),
            };
            let values = if clamped.is_empty() {
                row
            } else {
                let warn_due = slot
                    .last_clamp_warn_us
                    .is_none_or(|at| timestamp_us >= at.saturating_add(CLAMP_WARN_INTERVAL_US));
                if warn_due {
                    slot.last_clamp_warn_us = Some(timestamp_us);
                    let names: Vec<&str> =
                        clamped.iter().map(|i| slot.fields[*i].name.as_str()).collect();
                    log::warn!(
                        "[saturated] group '{}': values out of range for their dtype were \
                         clamped: {}",
                        slot.name,
                        names.join(", ")
                    );
                }
                let decoded = match self.actions {
                    true => decode_action(&slot.fields, &payload).map(|(_, values)| values),
                    false => decode_group(&slot.fields, &payload),
                };
                decoded.unwrap_or(row)
            };
            packed.push(Packed { group: slot.name.clone(), payload, values });
        }
        Ok(packed)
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
        (GroupSender::new(&schema.state), schema)
    }

    fn values(pairs: &[(&str, TypedValue)]) -> Values {
        pairs.iter().map(|(k, v)| (k.to_string(), *v)).collect()
    }

    fn pack(
        sender: &mut GroupSender,
        values: &Values,
        timestamp_us: u64,
    ) -> PortalResult<Vec<Packed>> {
        sender.pack(Pack { values, only: None, timestamp_us, in_reply_to_us: None })
    }

    #[test]
    fn a_flat_map_is_split_into_its_groups() {
        let (mut sender, schema) = sender();
        let all = values(&[("j1", 0.5f32.into()), ("j2", 1.5f32.into()), ("vx", 7u8.into())]);
        let packed = pack(&mut sender, &all, 1_000_000).unwrap();
        assert_eq!(packed.iter().map(|p| p.group.as_str()).collect::<Vec<_>>(), ["arm", "base"]);
        assert_eq!(decode_group(&schema.state[0].fields, &packed[0].payload).unwrap(), [0.5, 1.5]);
        assert_eq!(packed[1].payload, [7]);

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
        assert_eq!(pack(&mut sender, &untyped, 1).unwrap()[0].payload, [255]);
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
        let mut sender = GroupSender::unthinned("state", &fields);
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
        let mut sender = GroupSender::unthinned("telemetry", &schema.state[1].fields);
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
            sender.pack(Pack { values, only: Some(only), timestamp_us: 1, in_reply_to_us: None })
        };
        assert_eq!(only(&mut sender, &base, "base").unwrap().len(), 1);
        assert!(matches!(only(&mut sender, &base, "arm"), Err(PortalError::UnknownField { .. })));
        assert!(matches!(only(&mut sender, &base, "leg"), Err(PortalError::UnknownGroup { .. })));
    }

    #[test]
    fn actions_carry_what_they_answer() {
        let schema = RobotSchema::parse(YAML).unwrap();
        let mut sender = GroupSender::actions(&schema.state);
        let mut answer = |vx: TypedValue, in_reply_to_us| {
            let base = values(&[("vx", vx)]);
            let pack = Pack { values: &base, only: None, timestamp_us: 5, in_reply_to_us };
            sender.pack(pack).unwrap().remove(0)
        };
        let packed = answer(9u8.into(), Some(42));
        let fields = &schema.state[1].fields;
        assert_eq!(decode_action(fields, &packed.payload).unwrap(), (Some(42), vec![9.0]));
        let clamped = answer(300.0f64.into(), Some(1_000_000));
        assert_eq!(clamped.values, [255.0]);
        assert_eq!(
            decode_action(fields, &clamped.payload).unwrap(),
            (Some(1_000_000), vec![255.0])
        );
    }

    #[test]
    fn telemetry_is_never_thinned() {
        let schema = RobotSchema::parse(YAML).unwrap();
        let mut sender = GroupSender::unthinned("telemetry", &schema.state[1].fields);
        let v = values(&[("vx", 1u8.into())]);
        assert_eq!(pack(&mut sender, &v, 10).unwrap().len(), 1);
        assert_eq!(pack(&mut sender, &v, 11).unwrap().len(), 1);
    }

    #[test]
    fn an_answer_is_spaced_by_the_observation_it_answers() {
        let mut sender = GroupSender::actions(&RobotSchema::parse(YAML).unwrap().state);
        let arm = values(&[("j1", 0.5f32.into()), ("j2", 1.5f32.into())]);
        let mut answer = |sent_us: u64, observed_us: Option<u64>| {
            let input = Pack {
                values: &arm,
                only: None,
                timestamp_us: sent_us,
                in_reply_to_us: observed_us,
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
