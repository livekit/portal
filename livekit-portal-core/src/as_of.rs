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

//! A view over recorded streams: the observations a peer would have built live, by sample index.
//! Samples arrive in timestamp order with no latency, so a tick waits only for a stream that
//! stopped, and only for its wait budget in recorded time.

use std::collections::HashMap;
use std::sync::Arc;

use livekit_portal_wire::{RobotSchema, View};

use crate::error::{PortalError, PortalResult};
use crate::frame::FramePayload;
use crate::sync::{
    PushFrame, PushValues, StreamKind, StreamSpec, Sync, SyncEvent, schema_streams, view_spec,
};
use crate::types::Source;

pub struct AsOf<'a> {
    pub schema: &'a RobotSchema,
    pub view: &'a View,
    /// Per state group or video of the view, the timestamps of its samples, ascending. A stream
    /// left out never sent a sample.
    pub timestamps: &'a HashMap<String, Vec<u64>>,
}

/// One observation of the view.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AsOfRow {
    pub timestamp_us: u64,
    /// In the view's `include` order.
    pub samples: Vec<AsOfSample>,
}

/// Which sample of a stream an observation takes, by its index in `AsOf::timestamps`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AsOfSample {
    Live(usize),
    /// Older than its `max_age`, under `stall_behavior: hold`.
    Held(usize),
    /// A stand-in, under `stall_behavior: omit`.
    Omitted,
}

/// A tick dropped under `stall_behavior: drop` has no row.
pub fn as_of(input: AsOf<'_>) -> PortalResult<Vec<AsOfRow>> {
    let AsOf { schema, view, timestamps } = input;
    let invalid = |e: String| PortalError::InvalidView(e);
    schema.validate_view(view).map_err(|e| invalid(e.to_string()))?;
    let streams = schema_streams(schema).into_iter().map(|spec| match spec.kind {
        // A group's one value is the index of its sample.
        StreamKind::Group { .. } => StreamSpec { kind: StreamKind::Group { fields: 1 }, ..spec },
        StreamKind::Video { .. } => spec,
    });
    let mut sync = Sync::<Indexed>::new(streams.collect());
    sync.add_view(view_spec(view)).map_err(|e| invalid(format!("{e:?}")))?;

    let ticker = ticker(schema, view);
    let mut samples: Vec<(u64, bool, &str, usize)> = Vec::new();
    for name in &view.include {
        let is_ticker = Some(name.as_str()) == ticker;
        let stamps = timestamps.get(name).map(Vec::as_slice).unwrap_or_default();
        samples.extend(stamps.iter().enumerate().map(|(i, ts)| (*ts, is_ticker, name.as_str(), i)));
    }
    // At equal timestamps the ticker goes last, so its tick finds the others' samples there.
    samples.sort_unstable();

    let mut rows = Vec::new();
    let mut collect = |events: Vec<SyncEvent<Indexed>>| {
        rows.extend(events.into_iter().filter_map(|event| row(view, event)));
    };
    for (timestamp_us, _, name, index) in samples {
        collect(sync.on_wake(timestamp_us));
        let events = match schema.video(name) {
            Some(_) => {
                let frame = Indexed { index, timestamp_us, source: Source::Live };
                sync.push_frame(PushFrame { video: name, frame, now_us: timestamp_us })
            }
            None => sync.push_values(PushValues {
                group: name,
                timestamp_us,
                values: Arc::new([index as f64]),
                now_us: timestamp_us,
            }),
        };
        collect(events);
    }
    collect(sync.on_wake(u64::MAX));
    Ok(rows)
}

fn ticker<'a>(schema: &RobotSchema, view: &'a View) -> Option<&'a str> {
    let first_group = || view.include.iter().find(|name| schema.state_group(name).is_some());
    view.tick.as_ref().or_else(first_group).or(view.include.first()).map(String::as_str)
}

fn row(view: &View, event: SyncEvent<Indexed>) -> Option<AsOfRow> {
    let SyncEvent::Observation(observation) = event else {
        return None;
    };
    let mut taken = HashMap::new();
    for (name, group) in &observation.groups {
        let index = group.values.first().map_or(0, |i| *i as usize);
        taken.insert(&**name, sample(group.source, index));
    }
    for (name, frame) in &observation.frames {
        taken.insert(&**name, sample(frame.source, frame.index));
    }
    let samples = view.include.iter().filter_map(|name| taken.get(name.as_str()).copied());
    Some(AsOfRow { timestamp_us: observation.timestamp_us, samples: samples.collect() })
}

fn sample(source: Source, index: usize) -> AsOfSample {
    match source {
        Source::Live => AsOfSample::Live(index),
        Source::Held => AsOfSample::Held(index),
        Source::Omitted => AsOfSample::Omitted,
    }
}

/// A recorded frame, by its index.
#[derive(Debug, Clone)]
struct Indexed {
    index: usize,
    timestamp_us: u64,
    source: Source,
}

impl FramePayload for Indexed {
    fn timestamp_us(&self) -> u64 {
        self.timestamp_us
    }

    fn source(&self) -> Source {
        self.source
    }

    fn set_source(&mut self, source: Source) {
        self.source = source;
    }

    fn size_bytes(&self) -> usize {
        0
    }

    fn placeholder(&self, _: &str, _: Option<&Self>) -> Self {
        Self { source: Source::Omitted, ..self.clone() }
    }

    fn blank(_: &str, _: u32, _: u32) -> Self {
        Self { index: 0, timestamp_us: 0, source: Source::Omitted }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use AsOfSample::{Held, Live, Omitted};

    const MS: u64 = 1_000;

    const YAML: &str = "
version: 2
state:
  - group: arm
    rate: 100
    fields: [{ name: j1, dtype: f32 }]
  - group: base
    rate: 10
    stall_behavior: hold
    fields: [{ name: vx, dtype: f32 }]
  - group: gripper
    rate: 10
    stall_behavior: omit
    fields: [{ name: open, dtype: f32 }]
videos:
  - { name: front, codec: h264, rate: 30, stall_behavior: omit, width: 64, height: 48 }
views: []
";

    fn view(include: &[&str], tick: Option<&str>) -> View {
        View {
            name: "v".into(),
            rate: 10.0,
            include: include.iter().map(|s| s.to_string()).collect(),
            tick: tick.map(str::to_string),
        }
    }

    fn every(period_ms: u64, from_ms: u64, to_ms: u64) -> Vec<u64> {
        (from_ms..to_ms).step_by(period_ms as usize).map(|t| t * MS).collect()
    }

    fn rows(view: &View, streams: &[(&str, Vec<u64>)]) -> Vec<(u64, Vec<AsOfSample>)> {
        let schema = RobotSchema::parse(YAML).unwrap();
        let timestamps = streams.iter().map(|(n, t)| (n.to_string(), t.clone())).collect();
        let rows = as_of(AsOf { schema: &schema, view, timestamps: &timestamps }).unwrap();
        rows.into_iter().map(|r| (r.timestamp_us / MS, r.samples)).collect()
    }

    #[test]
    fn each_tick_takes_the_newest_sample_at_or_before_it() {
        let v = view(&["arm", "base", "front"], None);
        let got = rows(
            &v,
            &[
                ("arm", every(10, 1000, 1210)),
                ("base", every(100, 950, 1250)),
                ("front", every(33, 990, 1250)),
            ],
        );
        // arm every 10 ms ticks the 10 Hz view every eighth sample: 0.8 of its period.
        let expected = [
            (1000, vec![Live(0), Live(0), Live(0)]),
            (1080, vec![Live(8), Live(1), Live(2)]),
            (1160, vec![Live(16), Live(2), Live(5)]),
        ];
        assert_eq!(got, expected);
    }

    #[test]
    fn a_stale_stream_falls_to_its_stall_behavior() {
        // (stream, rows expected once it stops after its first sample at 1000)
        let cases = [
            ("base", vec![(1000, Live(0)), (1080, Live(0)), (1160, Live(0)), (1240, Held(0))]),
            ("gripper", vec![(1000, Live(0)), (1080, Live(0)), (1160, Live(0)), (1240, Omitted)]),
        ];
        for (stream, expected) in cases {
            let v = view(&["arm", stream], None);
            let got = rows(&v, &[("arm", every(10, 1000, 1310)), (stream, vec![1000 * MS])]);
            let got: Vec<_> = got.into_iter().map(|(t, s)| (t, s[1])).collect();
            assert_eq!(got, expected, "{stream}");
        }
        // `drop`, arm's default: no row for a tick whose arm sample is stale. Ticked by base.
        let v = view(&["arm", "base"], Some("base"));
        let got = rows(&v, &[("arm", vec![1000 * MS]), ("base", every(100, 1000, 1400))]);
        assert_eq!(got.iter().map(|(t, _)| *t).collect::<Vec<_>>(), [1000]);
    }

    #[test]
    fn a_stream_that_never_sent_is_omitted_held_or_dropped() {
        let v = view(&["arm", "gripper", "front"], None);
        let got = rows(&v, &[("arm", every(10, 1000, 1110))]);
        assert_eq!(
            got,
            [(1000, vec![Live(0), Omitted, Omitted]), (1080, vec![Live(8), Omitted, Omitted])]
        );
        let v = view(&["arm", "base"], None);
        assert!(rows(&v, &[("arm", every(10, 1000, 1110))]).is_empty(), "nothing to hold");
    }

    #[test]
    fn a_view_that_does_not_fit_the_schema_is_refused() {
        let schema = RobotSchema::parse(YAML).unwrap();
        let v = view(&["nope"], None);
        let timestamps = HashMap::new();
        let error = as_of(AsOf { schema: &schema, view: &v, timestamps: &timestamps });
        assert!(matches!(error, Err(PortalError::InvalidView(_))), "{error:?}");
    }
}
