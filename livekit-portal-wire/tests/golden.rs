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

//! The vectors are plain JSON so an implementation in any language can test
//! against them. Regenerate after a deliberate format change with
//! `PORTAL_WIRE_REGENERATE=1 cargo test -p livekit-portal-wire --test golden`.

use std::path::PathBuf;
use std::time::Duration;

use livekit_portal_wire::schema::Field;
use livekit_portal_wire::{
    ActionSample, DType, DeclaredRpcs, FRAME_ENCODING, GroupKind, GroupValues, PROTOCOL_VERSION,
    ParticipantSchema, RobotSchema, Rpc, SCHEMA_ENCODING, decode_action, decode_group,
    encode_action, encode_group, schema_name, track_name,
};
use serde_json::{Value, json};

const WRITTEN: &str = include_str!("../vectors/robot.written.yaml");
const FLAT: &str =
    "version: 2\nstate:\n  - { name: j1, dtype: f32 }\n  - { name: grip, dtype: bool }\n";

/// `(kind, group, in_reply_to_ts_us, values in field order)`
type Sample = (GroupKind, &'static str, Option<u64>, &'static [f64]);

const SAMPLES: &[Sample] = &[
    (GroupKind::State, "arm.left", None, &[0.5, -1.25]),
    (GroupKind::State, "base", None, &[1.0, -0.5]),
    (
        GroupKind::State,
        "io",
        None,
        &[1.0, 200.0, -7.0, 40000.0, -70000.0, 3_000_000_000.0, -128.0, 2.5],
    ),
    (GroupKind::Action, "arm.left", None, &[0.25, 0.75]),
    (GroupKind::Action, "arm.left", Some(1_700_000_000_123_456), &[0.25, 0.75]),
];

/// A value that does not fit its dtype, and what is written instead.
const ENCODED: &[(DType, f64)] = &[
    (DType::U8, 300.0),
    (DType::U8, -1.0),
    (DType::I16, f64::NAN),
    (DType::I32, f64::INFINITY),
    (DType::U32, f64::NEG_INFINITY),
    (DType::F32, 1e40),
    (DType::F32, f64::NAN),
    (DType::Bool, f64::NAN),
    (DType::Bool, -3.0),
];

/// A bool byte, and whether it reads.
const BOOLS: &[(u8, bool)] = &[(0, true), (1, true), (2, false), (255, false)];

fn dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("vectors")
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn unhex(text: &str) -> Vec<u8> {
    (0..text.len()).step_by(2).map(|i| u8::from_str_radix(&text[i..i + 2], 16).unwrap()).collect()
}

/// JSON has no `NaN` or infinity: they are written as strings.
fn number(v: f64) -> Value {
    match v {
        _ if v.is_nan() => json!("NaN"),
        f64::INFINITY => json!("inf"),
        f64::NEG_INFINITY => json!("-inf"),
        _ => json!(v),
    }
}

fn field(name: &str, dtype: DType) -> Field {
    Field { name: name.to_string(), dtype, meta: Default::default() }
}

fn move_to() -> Rpc {
    Rpc {
        name: "move_to".into(),
        description: "Move the end effector to x, in metres.".into(),
        params: json!({ "type": "object", "properties": { "x": { "type": "number" } }, "required": ["x"] }),
        timeout: Duration::from_secs(10),
        hidden: false,
    }
}

fn stored_robot() -> String {
    DeclaredRpcs { written: WRITTEN, rpcs: &[move_to()] }.stored_yaml()
}

fn build() -> Value {
    let stored = stored_robot();
    let config = RobotSchema::parse(&stored).unwrap();
    let samples: Vec<Value> = SAMPLES
        .iter()
        .map(|(kind, group, in_reply_to_ts_us, values)| {
            let mut payload = Vec::new();
            let (kind_name, fields) = match kind {
                GroupKind::State => ("state", &config.state_group(group).unwrap().fields),
                GroupKind::Action => ("action", &config.action_group(group).unwrap().fields),
            };
            let clamped = match kind {
                GroupKind::State => encode_group(GroupValues { fields, values }, &mut payload),
                GroupKind::Action => encode_action(
                    ActionSample { fields, in_reply_to_ts_us: *in_reply_to_ts_us, values },
                    &mut payload,
                ),
            };
            assert_eq!(clamped, Ok(vec![]), "golden values must fit their dtypes");
            let values: serde_json::Map<String, Value> =
                fields.iter().zip(*values).map(|(f, v)| (f.name.clone(), json!(v))).collect();
            json!({
                "kind": kind_name,
                "group": group,
                "track": track_name(*kind, group),
                "in_reply_to_ts_us": in_reply_to_ts_us,
                "values": values,
                "payload_hex": hex(&payload),
            })
        })
        .collect();

    let encoded: Vec<Value> = ENCODED
        .iter()
        .map(|(dtype, value)| {
            let fields = [field("x", *dtype)];
            let mut payload = Vec::new();
            let clamped =
                encode_group(GroupValues { fields: &fields, values: &[*value] }, &mut payload);
            let read = decode_group(&fields, &payload).unwrap()[0];
            json!({
                "dtype": dtype.name(),
                "value": number(*value),
                "payload_hex": hex(&payload),
                "clamped": clamped.unwrap() == [0],
                "reads_back": number(read),
            })
        })
        .collect();

    let bools: Vec<Value> = BOOLS
        .iter()
        .map(|(byte, _)| {
            let read = decode_group(&[field("x", DType::Bool)], &[*byte]).ok();
            json!({ "payload_hex": hex(&[*byte]), "value": read.map(|v| v[0]) })
        })
        .collect();

    let flat = RobotSchema::parse(FLAT).unwrap();
    let group = &flat.state[0];
    let mut flat_payload = Vec::new();
    encode_group(GroupValues { fields: &group.fields, values: &[0.5, 1.0] }, &mut flat_payload)
        .unwrap();

    let participant = ParticipantSchema {
        meta: json!({ "description": "A pick and place policy.", "arms": 2 })
            .as_object()
            .unwrap()
            .clone(),
        rpcs: vec![move_to()],
    };
    let participant_yaml = participant.stored_yaml();

    json!({
        "protocol_version": PROTOCOL_VERSION,
        "schema_id": { "name": schema_name(&stored), "encoding": SCHEMA_ENCODING },
        "frame_encoding": FRAME_ENCODING,
        "yaml_file": "robot.yaml",
        "written_file": "robot.written.yaml",
        "declared_rpcs": [move_to().to_json()],
        "samples": samples,
        "encoded": encoded,
        "bools": bools,
        "flat": {
            "yaml": FLAT,
            "group": group.name,
            "track": track_name(GroupKind::State, &group.name),
            "values": { "j1": 0.5, "grip": 1.0 },
            "payload_hex": hex(&flat_payload),
        },
        "participant": {
            "meta": participant.meta,
            "declared_rpcs": [move_to().to_json()],
            "stored_yaml": participant_yaml,
            "name": schema_name(&participant_yaml),
        },
    })
}

#[test]
fn golden_vectors_match() {
    let built = build();
    let stored = stored_robot();
    if std::env::var_os("PORTAL_WIRE_REGENERATE").is_some() {
        let text = serde_json::to_string_pretty(&built).unwrap();
        std::fs::write(dir().join("golden.json"), text + "\n").unwrap();
        std::fs::write(dir().join("robot.yaml"), &stored).unwrap();
    }
    let read = |file: &str| std::fs::read_to_string(dir().join(file)).unwrap();
    assert_eq!(read("robot.yaml"), stored, "the stored schema changed; see the header");
    let vectors: Value = serde_json::from_str(&read("golden.json")).unwrap();
    assert_eq!(vectors, built, "the wire format changed; see the header of this file");
}

#[test]
fn golden_payloads_decode_to_their_values() {
    let config = RobotSchema::parse(&stored_robot()).unwrap();
    let text = std::fs::read_to_string(dir().join("golden.json")).unwrap();
    let stored: Value = serde_json::from_str(&text).unwrap();
    for sample in stored["samples"].as_array().unwrap() {
        let group = sample["group"].as_str().unwrap();
        let payload = unhex(sample["payload_hex"].as_str().unwrap());
        let (fields, values) = if sample["kind"] == "state" {
            let fields = &config.state_group(group).unwrap().fields;
            (fields, decode_group(fields, &payload).unwrap())
        } else {
            let fields = &config.action_group(group).unwrap().fields;
            let (in_reply_to_ts_us, values) = decode_action(fields, &payload).unwrap();
            assert_eq!(json!(in_reply_to_ts_us), sample["in_reply_to_ts_us"]);
            (fields, values)
        };
        for (field, value) in fields.iter().zip(values) {
            assert_eq!(
                sample["values"][&field.name].as_f64().unwrap(),
                value,
                "{group}.{}",
                field.name
            );
        }
    }
    for (byte, reads) in BOOLS {
        let read = decode_group(&[field("x", DType::Bool)], &[*byte]);
        assert_eq!(read.is_ok(), *reads, "bool byte {byte}");
    }
}
