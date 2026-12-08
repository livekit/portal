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

use livekit_portal_wire::{
    ActionSample, FRAME_ENCODING, GroupKind, PROTOCOL_VERSION, RobotSchema, SCHEMA_ENCODING,
    decode_action, decode_group, encode_action, encode_group, schema_name, track_name,
};
use serde_json::{Value, json};

const YAML: &str = include_str!("../vectors/robot.yaml");

/// `(kind, group, in_reply_to_us, values in field order)`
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

fn path() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("vectors/golden.json")
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn unhex(text: &str) -> Vec<u8> {
    (0..text.len()).step_by(2).map(|i| u8::from_str_radix(&text[i..i + 2], 16).unwrap()).collect()
}

fn build() -> Value {
    let config = RobotSchema::parse(YAML).unwrap();
    let samples: Vec<Value> = SAMPLES
        .iter()
        .map(|(kind, group, in_reply_to_us, values)| {
            let mut payload = Vec::new();
            let (kind_name, fields) = match kind {
                GroupKind::State => ("state", &config.state_group(group).unwrap().fields),
                GroupKind::Action => ("action", &config.action_group(group).unwrap().fields),
            };
            let clamped = match kind {
                GroupKind::State => encode_group(fields, values, &mut payload),
                GroupKind::Action => encode_action(
                    ActionSample { fields, in_reply_to_us: *in_reply_to_us, values },
                    &mut payload,
                ),
            };
            assert!(clamped.is_empty(), "golden values must fit their dtypes");
            let values: serde_json::Map<String, Value> =
                fields.iter().zip(*values).map(|(f, v)| (f.name.clone(), json!(v))).collect();
            json!({
                "kind": kind_name,
                "group": group,
                "track": track_name(*kind, group),
                "in_reply_to_us": in_reply_to_us,
                "values": values,
                "payload_hex": hex(&payload),
            })
        })
        .collect();
    json!({
        "protocol_version": PROTOCOL_VERSION,
        "schema_id": { "name": schema_name(YAML), "encoding": SCHEMA_ENCODING },
        "frame_encoding": FRAME_ENCODING,
        "yaml_file": "robot.yaml",
        "samples": samples,
    })
}

#[test]
fn golden_vectors_match() {
    let built = build();
    if std::env::var_os("PORTAL_WIRE_REGENERATE").is_some() {
        let text = serde_json::to_string_pretty(&built).unwrap();
        std::fs::write(path(), text + "\n").unwrap();
    }
    let stored: Value = serde_json::from_str(&std::fs::read_to_string(path()).unwrap()).unwrap();
    assert_eq!(stored, built, "the wire format changed; see the header of this file");
}

#[test]
fn golden_payloads_decode_to_their_values() {
    let config = RobotSchema::parse(YAML).unwrap();
    let stored: Value = serde_json::from_str(&std::fs::read_to_string(path()).unwrap()).unwrap();
    for sample in stored["samples"].as_array().unwrap() {
        let group = sample["group"].as_str().unwrap();
        let payload = unhex(sample["payload_hex"].as_str().unwrap());
        let (fields, values) = if sample["kind"] == "state" {
            let fields = &config.state_group(group).unwrap().fields;
            (fields, decode_group(fields, &payload).unwrap())
        } else {
            let fields = &config.action_group(group).unwrap().fields;
            let (in_reply_to_us, values) = decode_action(fields, &payload).unwrap();
            assert_eq!(json!(in_reply_to_us), sample["in_reply_to_us"]);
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
}
