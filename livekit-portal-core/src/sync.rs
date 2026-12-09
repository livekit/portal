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

//! One rule: an observation at `T` takes, from each stream in its view, the newest sample stamped
//! at or before `T`. Samples are never consumed, so views read the same streams at their own rates.
//! A tick waits for a stream only while its next sample could still be stamped at or before `T`,
//! and never past two view periods (`MIN_WAIT_BUDGET_US` at least).

use std::collections::{HashMap, VecDeque};
use std::sync::Arc;

use livekit_portal_wire::{self as wire, RobotSchema, StallBehavior};

use crate::frame::FramePayload;
use crate::types::Source;

/// A stream keeps at least this many samples, and as many as arrive while a tick of its
/// slowest view waits. The ceiling bounds memory whatever the schema declares.
const MIN_SAMPLES: usize = 128;
const MAX_SAMPLES: usize = 16_384;
/// A video keeps at most this many bytes of frames, and at least its newest: 43 decoded 1080p
/// frames, 14 once read as RGB.
/// Beyond it the oldest go, and a view whose next tick could still read them may drop or hold it.
pub const MAX_VIDEO_BYTES: usize = 128 << 20;
const MIN_WAIT_BUDGET_US: u64 = 150_000;
/// A stream that broke its declared spacing is trusted again after this many samples that kept it.
const REGULAR_RUN: u32 = 30;
/// A sample this much older than its stream's newest is on another timeline: the robot's clock
/// was set back, or the newest was stamped wrongly far ahead.
const TIMELINE_GAP_US: u64 = 1_000_000;

/// A sender thins to this, and a view relies on it to know a stream's next sample is not due yet.
/// 80% of the period, so a loop at the declared rate with up to 20% jitter keeps every sample.
pub fn min_gap_us(period_us: u64) -> u64 {
    period_us.saturating_mul(4) / 5
}

/// A sender's spacing of one stream to its rate.
#[derive(Debug, Default)]
pub struct Thinning {
    pub gap_us: u64,
    pub last_us: Option<u64>,
}

impl Thinning {
    pub fn new(period_us: u64) -> Self {
        Self { gap_us: min_gap_us(period_us), last_us: None }
    }

    /// Whether a sample stamped `timestamp_us` goes out, which it then counts as the last.
    /// Earlier than the last is a new timeline, not too soon: the first clock sync steps back.
    pub fn admit(&mut self, timestamp_us: u64) -> bool {
        let too_soon = self
            .last_us
            .is_some_and(|last| (last..last.saturating_add(self.gap_us)).contains(&timestamp_us));
        if !too_soon {
            self.last_us = Some(timestamp_us);
        }
        !too_soon
    }
}

/// How long a tick waits for a stream that is late.
fn wait_budget_us(view_period_us: u64) -> u64 {
    view_period_us.saturating_mul(2).max(MIN_WAIT_BUDGET_US)
}

#[derive(Debug, Clone, Copy)]
pub enum StreamKind {
    Group { fields: usize },
    Video { size: Option<(u32, u32)> },
}

#[derive(Debug)]
pub struct StreamSpec {
    pub name: Arc<str>,
    pub kind: StreamKind,
    pub period_us: u64,
    pub max_age_us: u64,
    pub stall_behavior: StallBehavior,
}

#[derive(Debug)]
pub struct ViewSpec {
    pub name: Arc<str>,
    pub period_us: u64,
    /// Stream names.
    pub include: Vec<String>,
    /// `None` is the first group, or else the first video.
    pub tick: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct SyncedGroup {
    /// In field order. Zeros when `source` is `Omitted`.
    pub values: Arc<[f64]>,
    /// The sample's own timestamp. 0 if the group was never heard from.
    pub timestamp_us: u64,
    pub source: Source,
}

#[derive(Debug)]
pub struct ViewObservation<F> {
    pub view: Arc<str>,
    /// `T`: the tick this observation describes.
    pub timestamp_us: u64,
    /// In the view's `include` order.
    pub groups: Vec<(Arc<str>, SyncedGroup)>,
    pub frames: Vec<(Arc<str>, F)>,
}

#[derive(Debug)]
pub enum SyncEvent<F> {
    Observation(ViewObservation<F>),
    /// A stream was stale and set to `drop`, or had nothing to hold yet.
    Dropped,
    /// A video's frames went over `MAX_VIDEO_BYTES`, and its oldest was let go.
    FrameEvicted {
        video: Arc<str>,
    },
    /// A stream went back in time by over `TIMELINE_GAP_US`, and started over.
    Restarted,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SyncError {
    UnknownStream { view: String, stream: String },
    EmptyView { view: String },
}

enum Payload<F> {
    Values(Arc<[f64]>),
    Frame(F),
}

struct Sample<F> {
    timestamp_us: u64,
    payload: Payload<F>,
}

struct Stream<F> {
    spec: StreamSpec,
    /// Ascending by timestamp.
    samples: VecDeque<Sample<F>>,
    /// Two samples came closer than `min_gap_us`, so "not due yet" can no longer be trusted.
    irregular: bool,
    /// Samples in a row at the declared spacing since then. Enough of them earn the trust back.
    regular_run: u32,
    /// A tick gave up waiting for this stream. None waits for it until it is heard from again.
    stalled: bool,
    placeholder: Option<F>,
    /// The most samples kept, from the views that read this stream.
    capacity: usize,
    /// Over `MAX_VIDEO_BYTES` once, which is logged once.
    evicting: bool,
}

impl<F: FramePayload> Stream<F> {
    fn newest_us(&self) -> Option<u64> {
        self.samples.back().map(|s| s.timestamp_us)
    }

    /// Counted afresh: a frame grows once its pixels are read as RGB.
    fn bytes(&self) -> usize {
        self.samples.iter().map(Sample::size_bytes).sum()
    }

    fn reset(&mut self) {
        self.samples.clear();
        self.irregular = false;
        self.regular_run = 0;
        self.stalled = false;
        self.placeholder = None;
    }
}

impl<F: FramePayload> Sample<F> {
    fn size_bytes(&self) -> usize {
        match &self.payload {
            Payload::Values(_) => 0,
            Payload::Frame(frame) => frame.size_bytes(),
        }
    }
}

struct Tick {
    timestamp_us: u64,
    /// Local time after which the tick stops waiting.
    deadline_us: u64,
}

struct View {
    spec: ViewSpec,
    streams: Vec<usize>,
    ticker: usize,
    last_tick_us: Option<u64>,
    pending: VecDeque<Tick>,
}

pub struct Sync<F> {
    streams: Vec<Stream<F>>,
    index: HashMap<String, usize>,
    views: Vec<View>,
}

impl<F: FramePayload> Sync<F> {
    pub fn new(streams: Vec<StreamSpec>) -> Self {
        let index = streams.iter().enumerate().map(|(i, s)| (s.name.to_string(), i)).collect();
        let streams = streams
            .into_iter()
            .map(|spec| Stream {
                spec,
                samples: VecDeque::new(),
                irregular: false,
                regular_run: 0,
                stalled: false,
                placeholder: None,
                capacity: MIN_SAMPLES,
                evicting: false,
            })
            .collect();
        Self { streams, index, views: Vec::new() }
    }

    /// Replaces one of the same name.
    pub fn add_view(&mut self, spec: ViewSpec) -> Result<(), SyncError> {
        let streams = spec
            .include
            .iter()
            .map(|name| {
                self.index.get(name).copied().ok_or_else(|| SyncError::UnknownStream {
                    view: spec.name.to_string(),
                    stream: name.clone(),
                })
            })
            .collect::<Result<Vec<_>, _>>()?;
        let is_group = |i: &&usize| matches!(self.streams[**i].spec.kind, StreamKind::Group { .. });
        let is_tick = |i: &&usize| spec.tick.as_deref() == Some(&*self.streams[**i].spec.name);
        let chosen = match &spec.tick {
            Some(_) => streams.iter().find(is_tick),
            None => streams.iter().find(is_group).or(streams.first()),
        };
        let Some(ticker) = chosen.copied() else {
            return Err(match spec.tick {
                Some(stream) if !streams.is_empty() => {
                    SyncError::UnknownStream { view: spec.name.to_string(), stream }
                }
                _ => SyncError::EmptyView { view: spec.name.to_string() },
            });
        };
        self.remove_view(&spec.name);
        self.views.push(View {
            spec,
            streams,
            ticker,
            last_tick_us: None,
            pending: VecDeque::new(),
        });
        self.size_streams();
        Ok(())
    }

    pub fn remove_view(&mut self, name: &str) {
        self.views.retain(|v| &*v.spec.name != name);
        self.size_streams();
    }

    /// A waiting tick reads the newest sample at or before it, so a stream holds what can
    /// arrive during the longest wait of the views that read it.
    fn size_streams(&mut self) {
        for (i, stream) in self.streams.iter_mut().enumerate() {
            let waits = self.views.iter().filter(|v| v.streams.contains(&i));
            let longest_us = waits.map(|v| wait_budget_us(v.spec.period_us)).max().unwrap_or(0);
            let arriving = longest_us / min_gap_us(stream.spec.period_us).max(1);
            let needed = usize::try_from(arriving).unwrap_or(MAX_SAMPLES).saturating_add(2);
            stream.capacity = needed.clamp(MIN_SAMPLES, MAX_SAMPLES);
        }
    }

    pub fn wants(&self, stream: &str) -> bool {
        let Some(index) = self.index.get(stream) else {
            return false;
        };
        self.views.iter().any(|v| v.streams.contains(index))
    }

    pub fn push_values(&mut self, input: PushValues<'_>) -> Vec<SyncEvent<F>> {
        let sample =
            Sample { timestamp_us: input.timestamp_us, payload: Payload::Values(input.values) };
        self.push(input.group, sample, input.now_us)
    }

    pub fn push_frame(&mut self, input: PushFrame<'_, F>) -> Vec<SyncEvent<F>> {
        let sample = Sample {
            timestamp_us: input.frame.timestamp_us(),
            payload: Payload::Frame(input.frame),
        };
        self.push(input.video, sample, input.now_us)
    }

    /// Call when local time reaches `next_deadline_us`.
    pub fn on_wake(&mut self, now_us: u64) -> Vec<SyncEvent<F>> {
        let events = self.resolve(now_us);
        self.prune();
        events
    }

    pub fn next_deadline_us(&self) -> Option<u64> {
        self.views.iter().filter_map(|v| v.pending.front()).map(|t| t.deadline_us).min()
    }

    pub fn clear(&mut self) {
        for index in 0..self.streams.len() {
            self.restart(index);
        }
    }

    /// Forgets the stream, and when the views it ticks last ticked.
    fn restart(&mut self, index: usize) {
        self.streams[index].reset();
        for view in self.views.iter_mut().filter(|v| v.ticker == index) {
            view.pending.clear();
            view.last_tick_us = None;
        }
    }

    fn push(&mut self, name: &str, sample: Sample<F>, now_us: u64) -> Vec<SyncEvent<F>> {
        let Some(&index) = self.index.get(name) else {
            return Vec::new();
        };
        let mut events = Vec::new();
        let timestamp_us = sample.timestamp_us;
        let stream = &mut self.streams[index];
        if stream
            .newest_us()
            .is_some_and(|newest| newest.saturating_sub(timestamp_us) > TIMELINE_GAP_US)
        {
            log::warn!(
                "[sync-restart] '{name}' went back in time by more than 1 s: starting it over on \
                 its clock"
            );
            self.restart(index);
            events.push(SyncEvent::Restarted);
        }
        let stream = &mut self.streams[index];
        if let Some(newest_us) = stream.newest_us() {
            if timestamp_us <= newest_us {
                return Vec::new();
            }
            let regular = timestamp_us - newest_us >= min_gap_us(stream.spec.period_us);
            stream.regular_run = if regular { stream.regular_run.saturating_add(1) } else { 0 };
            if stream.irregular && stream.regular_run >= REGULAR_RUN {
                stream.irregular = false;
            }
            if !stream.irregular && !regular {
                stream.irregular = true;
                log::warn!(
                    "'{name}' sent two samples {} us apart, closer than its declared rate allows; \
                     views now wait for a newer sample before using it",
                    timestamp_us - newest_us
                );
            }
        }
        stream.stalled = false;
        let is_frame = matches!(sample.payload, Payload::Frame(_));
        stream.samples.push_back(sample);
        if stream.samples.len() > stream.capacity {
            stream.samples.pop_front();
        }
        let mut bytes = if is_frame { stream.bytes() } else { 0 };
        while bytes > MAX_VIDEO_BYTES && stream.samples.len() > 1 {
            if !stream.evicting {
                stream.evicting = true;
                log::warn!(
                    "[sync-evicted] '{name}' holds over {} MiB of frames: dropping the oldest, \
                     so a view waiting on them may drop or hold a tick",
                    MAX_VIDEO_BYTES >> 20
                );
            }
            let Some(evicted) = stream.samples.pop_front() else {
                break;
            };
            bytes -= evicted.size_bytes();
            events.push(SyncEvent::FrameEvicted { video: stream.spec.name.clone() });
        }

        for view in self.views.iter_mut().filter(|v| v.ticker == index) {
            let due = view.last_tick_us.is_none_or(|last| {
                timestamp_us >= last.saturating_add(min_gap_us(view.spec.period_us))
            });
            if due {
                view.last_tick_us = Some(timestamp_us);
                let deadline_us = now_us.saturating_add(wait_budget_us(view.spec.period_us));
                view.pending.push_back(Tick { timestamp_us, deadline_us });
            }
        }

        events.extend(self.on_wake(now_us));
        events
    }

    fn resolve(&mut self, now_us: u64) -> Vec<SyncEvent<F>> {
        let mut events = Vec::new();
        for v in 0..self.views.len() {
            while let Some(tick) = self.views[v].pending.front() {
                let (t_us, expired) = (tick.timestamp_us, now_us >= tick.deadline_us);
                let waiting = |s: &Stream<F>| {
                    let Some(newest_us) = s.newest_us() else {
                        return !s.stalled;
                    };
                    let next_us = newest_us.saturating_add(min_gap_us(s.spec.period_us));
                    let due_later = !s.irregular && next_us > t_us;
                    // Timestamps only rise, so nothing at or before the tick can still arrive.
                    !(newest_us >= t_us || s.stalled || due_later)
                };
                if !expired && self.views[v].streams.iter().any(|&i| waiting(&self.streams[i])) {
                    break;
                }
                if expired {
                    for &i in &self.views[v].streams {
                        if waiting(&self.streams[i]) {
                            self.streams[i].stalled = true;
                        }
                    }
                }
                self.views[v].pending.pop_front();
                events.push(self.build(v, t_us));
            }
        }
        events
    }

    fn build(&mut self, view: usize, t_us: u64) -> SyncEvent<F> {
        let view = &self.views[view];
        let mut observation = ViewObservation {
            view: view.spec.name.clone(),
            timestamp_us: t_us,
            groups: Vec::new(),
            frames: Vec::new(),
        };
        for &i in &view.streams {
            let stream = &mut self.streams[i];
            let name = stream.spec.name.clone();
            let sample = stream.samples.iter().rev().find(|s| s.timestamp_us <= t_us);
            let fresh = sample.is_some_and(|s| t_us - s.timestamp_us <= stream.spec.max_age_us);
            let source = match (fresh, stream.spec.stall_behavior) {
                (true, _) => Source::Live,
                (false, StallBehavior::Hold) => Source::Held,
                (false, StallBehavior::Omit) => Source::Omitted,
                (false, StallBehavior::Drop) => return SyncEvent::Dropped,
            };
            match (stream.spec.kind, sample.map(|s| (&s.payload, s.timestamp_us))) {
                (StreamKind::Group { .. }, Some((Payload::Values(values), ts)))
                    if source != Source::Omitted =>
                {
                    let sample = SyncedGroup { values: values.clone(), timestamp_us: ts, source };
                    observation.groups.push((name, sample));
                }
                (StreamKind::Group { fields }, sample) if source == Source::Omitted => {
                    let sample = SyncedGroup {
                        values: vec![0.0; fields].into(),
                        timestamp_us: sample.map_or(0, |(_, ts)| ts),
                        source,
                    };
                    observation.groups.push((name, sample));
                }
                (StreamKind::Video { .. }, Some((Payload::Frame(frame), _))) => {
                    let frame = if source == Source::Omitted {
                        let placeholder = frame.placeholder(&name, stream.placeholder.as_ref());
                        stream.placeholder = Some(placeholder.clone());
                        placeholder
                    } else {
                        let mut frame = frame.clone();
                        frame.set_source(source);
                        frame
                    };
                    observation.frames.push((name, frame));
                }
                // Never heard from: the declared size shapes the placeholder.
                (StreamKind::Video { size: Some((width, height)) }, None)
                    if source == Source::Omitted =>
                {
                    let placeholder = match &stream.placeholder {
                        Some(placeholder) => placeholder.clone(),
                        None => F::blank(&name, width, height),
                    };
                    stream.placeholder = Some(placeholder.clone());
                    observation.frames.push((name, placeholder));
                }
                // Nothing to hold, or no frame or size to shape a placeholder on.
                _ => return SyncEvent::Dropped,
            }
        }
        SyncEvent::Observation(observation)
    }

    /// Keeps, per stream, the newest sample at or before the earliest tick that can still read it,
    /// and everything newer. With nothing pending, a view's next tick is no older than its ticker's
    /// newest sample, and before the ticker's first sample it can be anywhere.
    fn prune(&mut self) {
        for i in 0..self.streams.len() {
            let bound_us = self
                .views
                .iter()
                .filter(|v| v.streams.contains(&i))
                .map(|v| {
                    let pending = v.pending.front().map(|t| t.timestamp_us);
                    pending.or(self.streams[v.ticker].newest_us()).unwrap_or(0)
                })
                .min()
                .unwrap_or(u64::MAX);
            let stream = &mut self.streams[i];
            while stream.samples.get(1).is_some_and(|s| s.timestamp_us <= bound_us) {
                stream.samples.pop_front();
            }
        }
    }
}

/// Every state group and video of `schema`, as streams.
pub(crate) fn schema_streams(schema: &RobotSchema) -> Vec<StreamSpec> {
    let groups = schema.state.iter().map(|g| StreamSpec {
        name: g.name.as_str().into(),
        kind: StreamKind::Group { fields: g.fields.len() },
        period_us: g.period_us(),
        max_age_us: g.max_age_us(),
        stall_behavior: g.stall_behavior,
    });
    let videos = schema.videos.iter().map(|v| StreamSpec {
        name: v.name.as_str().into(),
        kind: StreamKind::Video { size: v.resolution },
        period_us: v.period_us(),
        max_age_us: v.max_age_us(),
        stall_behavior: v.stall_behavior,
    });
    groups.chain(videos).collect()
}

pub(crate) fn view_spec(view: &wire::View) -> ViewSpec {
    ViewSpec {
        name: view.name.as_str().into(),
        period_us: view.period_us(),
        include: view.include.clone(),
        tick: view.tick.clone(),
    }
}

pub struct PushValues<'a> {
    pub group: &'a str,
    pub timestamp_us: u64,
    pub values: Arc<[f64]>,
    pub now_us: u64,
}

pub struct PushFrame<'a, F> {
    pub video: &'a str,
    pub frame: F,
    pub now_us: u64,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Debug, Clone, PartialEq)]
    struct Frame {
        timestamp_us: u64,
        source: Source,
    }

    /// A raw 1080p frame.
    const FRAME_BYTES: usize = 1920 * 1080 * 3;

    thread_local! {
        /// Every frame's size, in `FRAME_BYTES`: frames grow while held, as when read as RGB.
        static FRAME_SIZE: std::cell::Cell<usize> = const { std::cell::Cell::new(1) };
    }

    impl FramePayload for Frame {
        fn size_bytes(&self) -> usize {
            FRAME_BYTES * FRAME_SIZE.get()
        }

        fn timestamp_us(&self) -> u64 {
            self.timestamp_us
        }

        fn source(&self) -> Source {
            self.source
        }

        fn set_source(&mut self, source: Source) {
            self.source = source;
        }

        fn placeholder(&self, _track_name: &str, _cached: Option<&Self>) -> Self {
            Frame { timestamp_us: self.timestamp_us, source: Source::Omitted }
        }

        fn blank(_track_name: &str, _width: u32, _height: u32) -> Self {
            Frame { timestamp_us: 0, source: Source::Omitted }
        }
    }

    const MS: u64 = 1_000;

    fn group(name: &str, rate: u64, stall_behavior: StallBehavior) -> StreamSpec {
        let period_us = 1_000_000 / rate;
        StreamSpec {
            name: name.into(),
            kind: StreamKind::Group { fields: 2 },
            period_us,
            max_age_us: 2 * period_us,
            stall_behavior,
        }
    }

    fn camera(name: &str, rate: u64, stall_behavior: StallBehavior) -> StreamSpec {
        StreamSpec { kind: StreamKind::Video { size: None }, ..group(name, rate, stall_behavior) }
    }

    fn view(name: &str, rate: u64, include: &[&str]) -> ViewSpec {
        ViewSpec {
            name: name.into(),
            period_us: 1_000_000 / rate,
            include: include.iter().map(|s| s.to_string()).collect(),
            tick: None,
        }
    }

    struct Rig {
        sync: Sync<Frame>,
        now_us: u64,
    }

    impl Rig {
        fn new(streams: Vec<StreamSpec>, views: Vec<ViewSpec>) -> Self {
            let mut sync = Sync::new(streams);
            for view in views {
                sync.add_view(view).unwrap();
            }
            Self { sync, now_us: 0 }
        }

        /// A sample whose first value is its own timestamp in ms.
        fn values(&mut self, group: &str, ts_ms: u64) -> Vec<SyncEvent<Frame>> {
            let values: Arc<[f64]> = vec![ts_ms as f64, 0.0].into();
            self.sync.push_values(PushValues {
                group,
                timestamp_us: ts_ms * MS,
                values,
                now_us: self.now_us,
            })
        }

        fn frame(&mut self, video: &str, ts_ms: u64) -> Vec<SyncEvent<Frame>> {
            let frame = Frame { timestamp_us: ts_ms * MS, source: Source::Live };
            self.sync.push_frame(PushFrame { video, frame, now_us: self.now_us })
        }

        fn wake_at(&mut self, now_ms: u64) -> Vec<SyncEvent<Frame>> {
            self.now_us = now_ms * MS;
            self.sync.on_wake(self.now_us)
        }
    }

    /// `(view, T ms, [(stream, sample ms, source)])` per observation, `None` per drop.
    type Seen = Option<(String, u64, Vec<(String, u64, Source)>)>;

    fn seen(events: Vec<SyncEvent<Frame>>) -> Vec<Seen> {
        events
            .into_iter()
            .map(|event| match event {
                SyncEvent::Observation(o) => {
                    let groups =
                        o.groups.into_iter().map(|(n, s)| (n, s.timestamp_us / MS, s.source));
                    let frames =
                        o.frames.into_iter().map(|(n, f)| (n, f.timestamp_us / MS, f.source));
                    let parts = groups.chain(frames).map(|(n, t, s)| (n.to_string(), t, s));
                    Some((o.view.to_string(), o.timestamp_us / MS, parts.collect()))
                }
                SyncEvent::Dropped => None,
                other => panic!("{other:?}"),
            })
            .collect()
    }

    fn obs(view: &str, t_ms: u64, parts: &[(&str, u64, Source)]) -> Seen {
        Some((view.into(), t_ms, parts.iter().map(|(n, t, s)| (n.to_string(), *t, *s)).collect()))
    }

    use Source::{Held, Live, Omitted};
    use StallBehavior::{Drop, Hold, Omit};

    #[test]
    fn an_irregular_ticker_does_not_wait_for_itself() {
        let mut rig = Rig::new(vec![group("arm", 30, Drop)], vec![view("v", 30, &["arm"])]);
        assert_eq!(seen(rig.values("arm", 1000)), [obs("v", 1000, &[("arm", 1000, Live)])]);
        assert!(rig.values("arm", 1010).is_empty(), "too soon for a tick");
        assert_eq!(seen(rig.values("arm", 1040)), [obs("v", 1040, &[("arm", 1040, Live)])]);
    }

    #[test]
    fn samples_before_the_first_tick_are_kept_for_it() {
        let streams = vec![group("base", 10, Drop), camera("front", 30, Drop)];
        let mut rig = Rig::new(streams, vec![view("v", 10, &["base", "front"])]);
        rig.frame("front", 990);
        rig.frame("front", 1023);
        assert_eq!(
            seen(rig.values("base", 1020)),
            [obs("v", 1020, &[("base", 1020, Live), ("front", 990, Live)])]
        );
    }

    #[test]
    fn only_the_stream_that_goes_back_in_time_starts_over() {
        let streams = vec![group("arm", 30, Drop), group("base", 10, Drop)];
        let views = vec![view("v", 30, &["arm"]), view("nav", 10, &["base"])];
        let mut rig = Rig::new(streams, views);
        rig.values("arm", 1000);
        rig.values("base", 900_000);
        let events = rig.values("base", 1000);
        assert!(matches!(events[..], [SyncEvent::Restarted, SyncEvent::Observation(_)]));
        assert_eq!(rig.sync.streams[0].samples.len(), 1, "arm keeps its samples");
        // arm's view still knows when it last ticked.
        assert!(rig.values("arm", 1010).is_empty());
    }

    #[test]
    fn a_stream_that_goes_back_in_time_starts_over() {
        let mut rig = Rig::new(vec![group("arm", 30, Drop)], vec![view("v", 30, &["arm"])]);
        rig.values("arm", 500_000);
        // Late by less than a second is only out of order.
        assert!(rig.values("arm", 499_500).is_empty());
        let mut events = rig.values("arm", 1000);
        assert!(matches!(events.remove(0), SyncEvent::Restarted));
        assert_eq!(seen(events), [obs("v", 1000, &[("arm", 1000, Live)])]);
        assert_eq!(seen(rig.values("arm", 1033)), [obs("v", 1033, &[("arm", 1033, Live)])]);

        // One sample stamped at the end of time does not end the view.
        rig.sync.push_values(PushValues {
            group: "arm",
            timestamp_us: u64::MAX,
            values: vec![0.0, 0.0].into(),
            now_us: 0,
        });
        let mut events = rig.values("arm", 1066);
        assert!(matches!(events.remove(0), SyncEvent::Restarted));
        assert_eq!(seen(events), [obs("v", 1066, &[("arm", 1066, Live)])]);
    }

    #[test]
    fn a_waiting_tick_keeps_its_sample_of_a_fast_stream() {
        let streams = vec![group("arm", 100, Drop), camera("front", 30, Hold)];
        let mut rig = Rig::new(streams, vec![view("v", 1, &["arm", "front"])]);
        rig.frame("front", 960);
        // The camera goes quiet, so the tick at 1000 waits its 2 s for it.
        let during: Vec<_> = (0..200).flat_map(|i| rig.values("arm", 1000 + i * 10)).collect();
        assert!(during.is_empty());
        assert_eq!(
            seen(rig.wake_at(2000))[0],
            obs("v", 1000, &[("arm", 1000, Live), ("front", 960, Live)])
        );
    }

    #[test]
    fn a_stream_that_keeps_its_rate_again_is_trusted_again() {
        let streams = vec![group("arm", 30, Drop), group("base", 10, Drop)];
        let mut rig = Rig::new(streams, vec![view("v", 30, &["arm", "base"])]);
        rig.values("base", 1000);
        rig.values("base", 1010);
        // base broke its spacing, so a tick waits for a newer base sample.
        // Without the break, 1010 + 80 > 1020 would settle this at once.
        assert!(rig.values("arm", 1020).is_empty());
        assert_eq!(
            seen(rig.values("base", 1110)),
            [obs("v", 1020, &[("arm", 1020, Live), ("base", 1010, Live)])]
        );
        for i in 2..=30 {
            rig.values("base", 1010 + i * 100);
        }
        // Thirty at the declared spacing later, "not due yet" holds again.
        assert_eq!(
            seen(rig.values("arm", 4020)),
            [obs("v", 4020, &[("arm", 4020, Live), ("base", 4010, Live)])]
        );
    }

    #[test]
    fn a_slower_view_thins_its_ticker() {
        let mut rig = Rig::new(vec![group("arm", 30, Drop)], vec![view("v", 10, &["arm"])]);
        let ticks: Vec<u64> = (0..10)
            .flat_map(|i| seen(rig.values("arm", 1000 + i * 33)))
            .map(|o| o.unwrap().1)
            .collect();
        assert_eq!(ticks, [1000, 1099, 1198, 1297]);
    }

    #[test]
    fn a_tick_takes_the_newest_sample_at_or_before_it() {
        let streams = vec![group("arm", 30, Drop), group("base", 10, Drop)];
        let mut rig = Rig::new(streams, vec![view("v", 30, &["arm", "base"])]);
        assert!(rig.values("base", 1000).is_empty());
        // base's next sample is not due before 1080, so nothing waits.
        assert_eq!(
            seen(rig.values("arm", 1010)),
            [obs("v", 1010, &[("arm", 1010, Live), ("base", 1000, Live)])]
        );
        assert_eq!(
            seen(rig.values("arm", 1043)),
            [obs("v", 1043, &[("arm", 1043, Live), ("base", 1000, Live)])]
        );
    }

    #[test]
    fn a_tick_waits_for_a_sample_that_is_due() {
        let streams = vec![group("arm", 30, Drop), group("base", 10, Drop)];
        let mut rig = Rig::new(streams, vec![view("v", 30, &["arm", "base"])]);
        rig.values("base", 1000);
        rig.values("arm", 1010);
        rig.values("arm", 1043);
        // base could have a sample stamped at or before 1090 on its way.
        assert!(rig.values("arm", 1090).is_empty());
        assert_eq!(
            seen(rig.values("base", 1085)),
            [obs("v", 1090, &[("arm", 1090, Live), ("base", 1085, Live)])]
        );
        assert!(rig.values("arm", 1190).is_empty());
        assert_eq!(
            seen(rig.values("base", 1195)),
            [obs("v", 1190, &[("arm", 1190, Live), ("base", 1085, Live)])]
        );
    }

    #[test]
    fn frames_follow_the_same_rule() {
        let streams = vec![group("arm", 30, Drop), camera("front", 30, Drop)];
        let mut rig = Rig::new(streams, vec![view("v", 30, &["arm", "front"])]);
        rig.frame("front", 990);
        assert!(rig.values("arm", 1020).is_empty());
        assert!(rig.values("arm", 1053).is_empty());
        assert_eq!(
            seen(rig.frame("front", 1023)),
            [obs("v", 1020, &[("arm", 1020, Live), ("front", 990, Live)])]
        );
        assert_eq!(
            seen(rig.frame("front", 1056)),
            [obs("v", 1053, &[("arm", 1053, Live), ("front", 1023, Live)])]
        );
    }

    #[test]
    fn two_views_read_the_same_streams() {
        let streams = vec![group("arm", 30, Drop), group("base", 10, Drop)];
        let views = vec![view("fast", 30, &["arm"]), view("nav", 10, &["base", "arm"])];
        let mut rig = Rig::new(streams, views);
        assert_eq!(seen(rig.values("arm", 1000)), [obs("fast", 1000, &[("arm", 1000, Live)])]);
        assert_eq!(
            seen(rig.values("base", 1005)),
            [obs("nav", 1005, &[("base", 1005, Live), ("arm", 1000, Live)])]
        );
        assert_eq!(seen(rig.values("arm", 1033)), [obs("fast", 1033, &[("arm", 1033, Live)])]);
    }

    #[test]
    fn a_silent_stream_stops_the_wait_at_the_budget() {
        let streams = vec![group("arm", 30, Drop), group("base", 10, Hold)];
        let mut rig = Rig::new(streams, vec![view("v", 30, &["arm", "base"])]);
        rig.values("base", 1000);
        rig.values("arm", 1010);
        assert!(rig.values("arm", 1300).is_empty());
        assert_eq!(rig.sync.next_deadline_us(), Some(150 * MS));
        assert!(rig.wake_at(149).is_empty());
        assert_eq!(
            seen(rig.wake_at(150)),
            [obs("v", 1300, &[("arm", 1300, Live), ("base", 1000, Held)])]
        );
        assert_eq!(rig.sync.next_deadline_us(), None);
        assert_eq!(
            seen(rig.values("arm", 1333)),
            [obs("v", 1333, &[("arm", 1333, Live), ("base", 1000, Held)])]
        );
        rig.values("base", 1340);
        assert_eq!(
            seen(rig.values("arm", 1366)),
            [obs("v", 1366, &[("arm", 1366, Live), ("base", 1340, Live)])]
        );
    }

    #[test]
    fn stale_streams_resolve_by_stall_behavior() {
        for (behavior, want) in [
            (Drop, None),
            (Hold, obs("v", 1500, &[("arm", 1500, Live), ("base", 1000, Held)])),
            (Omit, obs("v", 1500, &[("arm", 1500, Live), ("base", 1000, Omitted)])),
        ] {
            let streams = vec![group("arm", 30, Drop), group("base", 10, behavior)];
            let mut rig = Rig::new(streams, vec![view("v", 30, &["arm", "base"])]);
            rig.values("base", 1000);
            rig.values("arm", 1500);
            assert_eq!(seen(rig.wake_at(150)), [want], "{behavior:?}");
        }
    }

    #[test]
    fn an_omitted_group_is_zeros() {
        let streams = vec![group("arm", 30, Drop), group("base", 10, Omit)];
        let mut rig = Rig::new(streams, vec![view("v", 30, &["arm", "base"])]);
        rig.values("arm", 1000);
        let events = rig.wake_at(150);
        let [SyncEvent::Observation(o)] = events.as_slice() else {
            panic!("expected one observation, got {events:?}");
        };
        let (_, base) = &o.groups[1];
        assert_eq!((&*base.values, base.timestamp_us, base.source), (&[0.0, 0.0][..], 0, Omitted));
    }

    #[test]
    fn an_omitted_camera_gets_a_placeholder() {
        let streams = vec![group("arm", 30, Drop), camera("front", 30, Omit)];
        let mut rig = Rig::new(streams, vec![view("v", 30, &["arm", "front"])]);
        rig.frame("front", 1000);
        rig.values("arm", 1500);
        assert_eq!(
            seen(rig.wake_at(150)),
            [obs("v", 1500, &[("arm", 1500, Live), ("front", 1000, Omitted)])]
        );
    }

    #[test]
    fn a_camera_never_heard_from_gets_a_placeholder_of_its_declared_size() {
        let sized = StreamSpec {
            kind: StreamKind::Video { size: Some((640, 480)) },
            ..camera("front", 30, Omit)
        };
        let streams = vec![
            group("arm", 30, Drop),
            sized,
            camera("wrist", 30, Omit),
            camera("rear", 30, Hold),
        ];
        let views = vec![
            view("sized", 30, &["arm", "front"]),
            view("unsized", 30, &["arm", "wrist"]),
            view("held", 30, &["arm", "rear"]),
        ];
        let mut rig = Rig::new(streams, views);
        rig.values("arm", 1500);
        assert_eq!(
            seen(rig.wake_at(150)),
            [obs("sized", 1500, &[("arm", 1500, Live), ("front", 0, Omitted)]), None, None,]
        );
    }

    #[test]
    fn a_view_ticks_on_the_stream_it_names() {
        let streams = vec![group("arm", 30, Hold), group("base", 30, Hold)];
        let by_base = ViewSpec { tick: Some("base".into()), ..view("v", 30, &["arm", "base"]) };
        let mut rig = Rig::new(streams, vec![by_base]);
        rig.values("arm", 1000);
        assert!(rig.values("arm", 1040).is_empty());
        assert_eq!(
            seen(rig.values("base", 1050)),
            [obs("v", 1050, &[("arm", 1040, Live), ("base", 1050, Live)])]
        );
        let not_included = ViewSpec { tick: Some("nope".into()), ..view("w", 30, &["arm"]) };
        assert_eq!(
            rig.sync.add_view(not_included),
            Err(SyncError::UnknownStream { view: "w".into(), stream: "nope".into() })
        );
    }

    #[test]
    fn out_of_order_and_unknown_samples_are_ignored() {
        let mut rig = Rig::new(vec![group("arm", 30, Drop)], vec![view("v", 30, &["arm"])]);
        assert_eq!(seen(rig.values("arm", 1000)).len(), 1);
        assert!(rig.values("arm", 1000).is_empty());
        assert!(rig.values("arm", 900).is_empty());
        assert!(rig.values("nope", 2000).is_empty());
    }

    #[test]
    fn buffers_stay_bounded() {
        let streams = vec![group("slow", 1, Hold), camera("front", 30, Hold)];
        let mut rig = Rig::new(streams, vec![view("v", 1, &["slow", "front"])]);
        rig.values("slow", 1000);
        for i in 0..100 {
            rig.frame("front", 1000 + i * 33);
        }
        rig.values("slow", 4300);
        rig.frame("front", 4301);
        assert!(rig.sync.streams[1].samples.len() <= 2, "{}", rig.sync.streams[1].samples.len());
        assert_eq!(rig.sync.streams[0].samples.len(), 1);

        let mut unread = Rig::new(vec![group("arm", 30, Drop)], vec![]);
        for i in 0..10 {
            unread.values("arm", 1000 + i * 33);
        }
        assert_eq!(unread.sync.streams[0].samples.len(), 1);
    }

    #[test]
    fn a_video_keeps_at_most_its_byte_budget() {
        let streams = vec![group("slow", 1, Hold), camera("front", 30, Hold)];
        let mut rig = Rig::new(streams, vec![view("v", 1, &["slow", "front"])]);
        rig.values("slow", 1000);
        // Until slow's next sample, its view may still read any frame since 1000.
        let mut evicted = 0;
        for i in 0..60 {
            let events = rig.frame("front", 1000 + i * 33);
            evicted +=
                events.iter().filter(|e| matches!(e, SyncEvent::FrameEvicted { .. })).count();
        }
        let front = &rig.sync.streams[1];
        assert_eq!(front.samples.len(), MAX_VIDEO_BYTES / FRAME_BYTES);
        assert_eq!(front.bytes(), front.samples.len() * FRAME_BYTES);
        assert_eq!(evicted, 60 - front.samples.len());

        // Frames held grow, and the next push counts them as they are now.
        FRAME_SIZE.set(2);
        rig.frame("front", 1000 + 60 * 33);
        assert_eq!(rig.sync.streams[1].samples.len(), MAX_VIDEO_BYTES / (2 * FRAME_BYTES));
    }

    #[test]
    fn views_can_be_added_replaced_and_removed() {
        let mut rig = Rig::new(vec![group("arm", 30, Drop), group("base", 10, Drop)], vec![]);
        assert!(!rig.sync.wants("arm"));
        rig.sync.add_view(view("v", 30, &["arm"])).unwrap();
        rig.sync.add_view(view("v", 10, &["base"])).unwrap();
        assert_eq!(rig.sync.views.len(), 1);
        assert!(rig.sync.wants("base") && !rig.sync.wants("arm"));
        assert_eq!(
            rig.sync.add_view(view("w", 10, &["nope"])),
            Err(SyncError::UnknownStream { view: "w".into(), stream: "nope".into() })
        );
        assert_eq!(
            rig.sync.add_view(view("w", 10, &[])),
            Err(SyncError::EmptyView { view: "w".into() })
        );
        rig.sync.remove_view("v");
        assert!(rig.values("base", 1000).is_empty());
    }

    #[test]
    fn a_view_without_a_group_ticks_on_its_first_camera() {
        let streams = vec![camera("front", 30, Drop), camera("wrist", 15, Hold)];
        let mut rig = Rig::new(streams, vec![view("v", 30, &["front", "wrist"])]);
        rig.frame("wrist", 1000);
        assert_eq!(
            seen(rig.frame("front", 1010)),
            [obs("v", 1010, &[("front", 1010, Live), ("wrist", 1000, Live)])]
        );
    }

    #[test]
    fn clear_forgets_everything() {
        let streams = vec![group("arm", 30, Drop), group("base", 10, Drop)];
        let mut rig = Rig::new(streams, vec![view("v", 30, &["arm", "base"])]);
        rig.values("arm", 5000);
        rig.sync.clear();
        assert_eq!(rig.sync.next_deadline_us(), None);
        rig.values("base", 1000);
        assert_eq!(seen(rig.values("arm", 1010)).len(), 1);
    }
}
