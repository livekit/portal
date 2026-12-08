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
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use parking_lot::Mutex;

use crate::types::TimeSyncSource;

/// Counters are cumulative since construction or the last `reset_metrics()`.
#[derive(Debug, Clone, Default)]
pub struct PortalMetrics {
    pub sync: SyncMetrics,
    pub transport: TransportMetrics,
    pub rtt: RttMetrics,
    pub time_sync: TimeSyncMetrics,
    pub policy: PolicyMetrics,
}

#[derive(Debug, Clone, Default)]
pub struct SyncMetrics {
    pub observations_emitted: u64,
    /// Subset of `observations_emitted` with a sample older than its `max_age` (`hold`).
    pub held_observations_emitted: u64,
    /// Ticks skipped because a stale group or camera was set to `drop`.
    pub observations_dropped: u64,
    pub frames_omitted: HashMap<String, u64>,
    /// Age of the oldest live sample in each observation, over the last 256.
    pub sample_age_us_p50: Option<u64>,
    pub sample_age_us_p95: Option<u64>,
}

#[derive(Debug, Clone, Default)]
pub struct TransportMetrics {
    pub frames_sent: HashMap<String, u64>,
    pub frames_received: HashMap<String, u64>,
    pub states_sent: u64,
    pub states_received: u64,
    pub actions_sent: u64,
    pub actions_received: u64,
    /// Older than their group's `max_age` on arrival.
    pub actions_dropped_stale: u64,
    pub telemetry_sent: u64,
    pub telemetry_received: u64,
    /// RFC 3550 inter-arrival jitter (EWMA, α=1/16).
    pub frame_jitter_us: HashMap<String, u64>,
    pub state_jitter_us: u64,
    pub action_jitter_us: u64,
}

/// From the observation an action answers (`in_reply_to_ts_us`) to the action's local receive time.
#[derive(Debug, Clone, Default)]
pub struct PolicyMetrics {
    pub e2e_us_p50: Option<u64>,
    pub e2e_us_p95: Option<u64>,
    pub correlated_received: u64,
}

/// Clock sync with the robot. Not cleared by `reset_metrics()`, apart from
/// the counters: zeroing `synced` or `offset_us` would look like lost sync.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TimeSyncMetrics {
    pub source: TimeSyncSource,
    pub synced: bool,
    /// Robot clock minus local clock, as currently applied to `now_us()`.
    pub offset_us: i64,
    /// `None` until synced, and always in `system` mode, where nothing is applied.
    pub uncertainty_us: Option<u64>,
    /// Latest measured offset, applied or not. Non-zero in `system` mode: the hosts drifted apart.
    pub measured_offset_us: Option<i64>,
    pub resyncs: u64,
    pub samples_rejected: u64,
}

#[derive(Debug, Clone, Default)]
pub struct RttMetrics {
    pub rtt_us_last: Option<u64>,
    pub rtt_us_mean: Option<u64>,
    pub rtt_us_p95: Option<u64>,
    pub pings_sent: u64,
    pub pongs_received: u64,
}

const SAMPLE_RING_CAP: usize = 256;

#[derive(Clone, Copy, PartialEq, Eq)]
#[doc(hidden)]
pub enum DataStream {
    State,
    Action,
    Telemetry,
}

#[doc(hidden)]
pub struct MetricsRegistry {
    per_track: Mutex<HashMap<String, Arc<TrackMetrics>>>,

    states_sent: AtomicU64,
    states_received: AtomicU64,
    actions_sent: AtomicU64,
    actions_received: AtomicU64,
    actions_dropped_stale: AtomicU64,
    telemetry_sent: AtomicU64,
    telemetry_received: AtomicU64,
    state_jitter: Mutex<JitterState>,
    action_jitter: Mutex<JitterState>,
    e2e_samples: Mutex<SampleRing>,
    correlated_received: AtomicU64,

    observations_emitted: AtomicU64,
    held_observations_emitted: AtomicU64,
    observations_dropped: AtomicU64,
    sample_ages: Mutex<SampleRing>,

    rtt_samples: Mutex<SampleRing>,
    // 0 sentinel = "no sample yet"; samples of 0 are bumped to 1 on record.
    rtt_last: AtomicU64,
    pings_sent: AtomicU64,
    pongs_received: AtomicU64,
}

impl Default for MetricsRegistry {
    fn default() -> Self {
        Self::new()
    }
}

impl MetricsRegistry {
    pub fn new() -> Self {
        Self {
            per_track: Mutex::new(HashMap::new()),
            states_sent: AtomicU64::new(0),
            states_received: AtomicU64::new(0),
            actions_sent: AtomicU64::new(0),
            actions_received: AtomicU64::new(0),
            actions_dropped_stale: AtomicU64::new(0),
            telemetry_sent: AtomicU64::new(0),
            telemetry_received: AtomicU64::new(0),
            state_jitter: Mutex::new(JitterState::default()),
            action_jitter: Mutex::new(JitterState::default()),
            e2e_samples: Mutex::new(SampleRing::new(SAMPLE_RING_CAP)),
            correlated_received: AtomicU64::new(0),
            observations_emitted: AtomicU64::new(0),
            held_observations_emitted: AtomicU64::new(0),
            observations_dropped: AtomicU64::new(0),
            sample_ages: Mutex::new(SampleRing::new(SAMPLE_RING_CAP)),
            rtt_samples: Mutex::new(SampleRing::new(SAMPLE_RING_CAP)),
            rtt_last: AtomicU64::new(0),
            pings_sent: AtomicU64::new(0),
            pongs_received: AtomicU64::new(0),
        }
    }

    pub fn track(&self, name: &str) -> Arc<TrackMetrics> {
        self.per_track.lock().entry(name.to_string()).or_default().clone()
    }

    pub fn bump_sent(&self, stream: DataStream) {
        match stream {
            DataStream::State => self.states_sent.fetch_add(1, Ordering::Relaxed),
            DataStream::Action => self.actions_sent.fetch_add(1, Ordering::Relaxed),
            DataStream::Telemetry => self.telemetry_sent.fetch_add(1, Ordering::Relaxed),
        };
    }

    pub fn record_stale_action(&self) {
        self.actions_dropped_stale.fetch_add(1, Ordering::Relaxed);
    }

    pub fn record_received(&self, stream: DataStream, send_ts_us: u64, recv_ts_us: u64) {
        match stream {
            DataStream::State => {
                self.states_received.fetch_add(1, Ordering::Relaxed);
                self.state_jitter.lock().sample(send_ts_us, recv_ts_us);
            }
            DataStream::Action => {
                self.actions_received.fetch_add(1, Ordering::Relaxed);
                self.action_jitter.lock().sample(send_ts_us, recv_ts_us);
            }
            DataStream::Telemetry => {
                self.telemetry_received.fetch_add(1, Ordering::Relaxed);
            }
        }
    }

    /// Skips a receive time not after `reply_ts` (clock skew) rather than record a wrapped u64.
    pub fn record_e2e(&self, in_reply_to_ts_us: Option<u64>, recv_ts_us: u64) {
        let Some(reply_ts) = in_reply_to_ts_us else { return };
        if recv_ts_us <= reply_ts {
            return;
        }
        self.correlated_received.fetch_add(1, Ordering::Relaxed);
        self.e2e_samples.lock().push(recv_ts_us - reply_ts);
    }

    pub fn record_observation(&self, oldest_age_us: u64) {
        self.observations_emitted.fetch_add(1, Ordering::Relaxed);
        self.sample_ages.lock().push(oldest_age_us);
    }

    pub fn record_held_observation(&self) {
        self.held_observations_emitted.fetch_add(1, Ordering::Relaxed);
    }

    pub fn record_observation_dropped(&self) {
        self.observations_dropped.fetch_add(1, Ordering::Relaxed);
    }

    pub fn record_ping_sent(&self) {
        self.pings_sent.fetch_add(1, Ordering::Relaxed);
    }

    pub fn record_rtt(&self, rtt_us: u64) {
        self.pongs_received.fetch_add(1, Ordering::Relaxed);
        self.rtt_samples.lock().push(rtt_us);
        self.rtt_last.store(rtt_us.max(1), Ordering::Relaxed);
    }

    pub fn snapshot(&self) -> PortalMetrics {
        let mut frames_sent = HashMap::new();
        let mut frames_received = HashMap::new();
        let mut frame_jitter_us = HashMap::new();
        let mut frames_omitted = HashMap::new();
        for (name, t) in self.per_track.lock().iter() {
            frames_sent.insert(name.clone(), t.frames_sent.load(Ordering::Relaxed));
            frames_received.insert(name.clone(), t.frames_received.load(Ordering::Relaxed));
            frame_jitter_us.insert(name.clone(), t.jitter.lock().jitter_us);
            frames_omitted.insert(name.clone(), t.frames_omitted.load(Ordering::Relaxed));
        }

        let (age_p50, age_p95) = {
            let ring = self.sample_ages.lock();
            (ring.percentile(0.50), ring.percentile(0.95))
        };
        let (rtt_mean, rtt_p95) = {
            let ring = self.rtt_samples.lock();
            (ring.mean(), ring.percentile(0.95))
        };
        let rtt_last_raw = self.rtt_last.load(Ordering::Relaxed);
        let rtt_us_last = (rtt_last_raw != 0).then_some(rtt_last_raw);

        let (e2e_p50, e2e_p95) = {
            let ring = self.e2e_samples.lock();
            (ring.percentile(0.50), ring.percentile(0.95))
        };

        PortalMetrics {
            sync: SyncMetrics {
                observations_emitted: self.observations_emitted.load(Ordering::Relaxed),
                held_observations_emitted: self.held_observations_emitted.load(Ordering::Relaxed),
                observations_dropped: self.observations_dropped.load(Ordering::Relaxed),
                frames_omitted,
                sample_age_us_p50: age_p50,
                sample_age_us_p95: age_p95,
            },
            transport: TransportMetrics {
                frames_sent,
                frames_received,
                states_sent: self.states_sent.load(Ordering::Relaxed),
                states_received: self.states_received.load(Ordering::Relaxed),
                actions_sent: self.actions_sent.load(Ordering::Relaxed),
                actions_received: self.actions_received.load(Ordering::Relaxed),
                actions_dropped_stale: self.actions_dropped_stale.load(Ordering::Relaxed),
                telemetry_sent: self.telemetry_sent.load(Ordering::Relaxed),
                telemetry_received: self.telemetry_received.load(Ordering::Relaxed),
                frame_jitter_us,
                state_jitter_us: self.state_jitter.lock().jitter_us,
                action_jitter_us: self.action_jitter.lock().jitter_us,
            },
            rtt: RttMetrics {
                rtt_us_last,
                rtt_us_mean: rtt_mean,
                rtt_us_p95: rtt_p95,
                pings_sent: self.pings_sent.load(Ordering::Relaxed),
                pongs_received: self.pongs_received.load(Ordering::Relaxed),
            },
            // Owned by the clock; `PortalCore::metrics` fills it in.
            time_sync: TimeSyncMetrics::default(),
            policy: PolicyMetrics {
                e2e_us_p50: e2e_p50,
                e2e_us_p95: e2e_p95,
                correlated_received: self.correlated_received.load(Ordering::Relaxed),
            },
        }
    }

    pub fn reset(&self) {
        self.states_sent.store(0, Ordering::Relaxed);
        self.states_received.store(0, Ordering::Relaxed);
        self.actions_sent.store(0, Ordering::Relaxed);
        self.actions_received.store(0, Ordering::Relaxed);
        self.actions_dropped_stale.store(0, Ordering::Relaxed);
        self.telemetry_sent.store(0, Ordering::Relaxed);
        self.telemetry_received.store(0, Ordering::Relaxed);
        *self.state_jitter.lock() = JitterState::default();
        *self.action_jitter.lock() = JitterState::default();
        self.e2e_samples.lock().clear();
        self.correlated_received.store(0, Ordering::Relaxed);
        self.observations_emitted.store(0, Ordering::Relaxed);
        self.held_observations_emitted.store(0, Ordering::Relaxed);
        self.observations_dropped.store(0, Ordering::Relaxed);
        self.sample_ages.lock().clear();
        self.rtt_samples.lock().clear();
        self.rtt_last.store(0, Ordering::Relaxed);
        self.pings_sent.store(0, Ordering::Relaxed);
        self.pongs_received.store(0, Ordering::Relaxed);
        for t in self.per_track.lock().values() {
            t.frames_sent.store(0, Ordering::Relaxed);
            t.frames_received.store(0, Ordering::Relaxed);
            t.frames_omitted.store(0, Ordering::Relaxed);
            *t.jitter.lock() = JitterState::default();
        }
    }
}

#[derive(Default)]
#[doc(hidden)]
pub struct TrackMetrics {
    pub frames_sent: AtomicU64,
    pub frames_received: AtomicU64,
    pub frames_omitted: AtomicU64,
    pub jitter: Mutex<JitterState>,
}

impl TrackMetrics {
    pub fn record_sent(&self) {
        self.frames_sent.fetch_add(1, Ordering::Relaxed);
    }

    pub fn record_received(&self, send_ts_us: u64, recv_ts_us: u64) {
        self.frames_received.fetch_add(1, Ordering::Relaxed);
        self.jitter.lock().sample(send_ts_us, recv_ts_us);
    }

    pub fn record_frame_omitted(&self) {
        self.frames_omitted.fetch_add(1, Ordering::Relaxed);
    }
}

#[derive(Default)]
#[doc(hidden)]
pub struct JitterState {
    last_send_ts: Option<u64>,
    last_recv_ts: Option<u64>,
    pub jitter_us: u64,
}

impl JitterState {
    /// RFC 3550: `J += (|D| − J) / 16`, `D = (recv − last_recv) − (send − last_send)`. `recv` must be
    /// on a local clock that never steps, or a sync correction reads as jitter.
    pub fn sample(&mut self, send_ts_us: u64, recv_ts_us: u64) {
        if let (Some(ls), Some(lr)) = (self.last_send_ts, self.last_recv_ts) {
            let d_recv = recv_ts_us as i128 - lr as i128;
            let d_send = send_ts_us as i128 - ls as i128;
            let abs_d = (d_recv - d_send).unsigned_abs() as u64;
            let j = self.jitter_us as i128;
            let next = j + ((abs_d as i128) - j) / 16;
            self.jitter_us = next.max(0) as u64;
        }
        self.last_send_ts = Some(send_ts_us);
        self.last_recv_ts = Some(recv_ts_us);
    }
}

/// Sort on read (N ≤ 256) keeps writes O(1).
#[doc(hidden)]
pub struct SampleRing {
    buf: Vec<u64>,
    cap: usize,
    idx: usize,
    len: usize,
}

impl SampleRing {
    pub fn new(cap: usize) -> Self {
        Self { buf: vec![0; cap], cap, idx: 0, len: 0 }
    }

    pub fn push(&mut self, v: u64) {
        self.buf[self.idx] = v;
        self.idx = (self.idx + 1) % self.cap;
        if self.len < self.cap {
            self.len += 1;
        }
    }

    pub fn clear(&mut self) {
        self.idx = 0;
        self.len = 0;
    }

    pub fn percentile(&self, p: f64) -> Option<u64> {
        if self.len == 0 {
            return None;
        }
        let mut v: Vec<u64> = self.buf[..self.len].to_vec();
        v.sort_unstable();
        let rank = ((p * (self.len as f64 - 1.0)).round() as usize).min(self.len - 1);
        Some(v[rank])
    }

    pub fn mean(&self) -> Option<u64> {
        if self.len == 0 {
            return None;
        }
        let sum: u128 = self.buf[..self.len].iter().map(|v| *v as u128).sum();
        Some((sum / self.len as u128) as u64)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ring_percentile_and_mean() {
        let mut r = SampleRing::new(4);
        assert_eq!(r.percentile(0.5), None);
        assert_eq!(r.mean(), None);
        for v in [10u64, 20, 30, 40] {
            r.push(v);
        }
        assert_eq!(r.mean(), Some(25));
        assert_eq!(r.percentile(0.0), Some(10));
        assert_eq!(r.percentile(1.0), Some(40));

        r.push(100);
        assert_eq!(r.len, 4);
        assert_eq!(r.mean(), Some((20 + 30 + 40 + 100) / 4));
    }

    #[test]
    fn jitter_converges_toward_deviation() {
        let mut j = JitterState::default();
        for i in 0..20u64 {
            j.sample(i * 1_000, i * 1_000);
        }
        assert_eq!(j.jitter_us, 0);

        for i in 0..50u64 {
            let send = i * 1_000;
            let recv = send + if i % 2 == 0 { 0 } else { 1_000 };
            j.sample(send, recv);
        }
        assert!(j.jitter_us > 0 && j.jitter_us < 1_500);
    }

    #[test]
    fn registry_snapshot_picks_up_track_counters() {
        let reg = MetricsRegistry::new();
        reg.track("cam1").record_sent();
        reg.track("cam1").record_sent();
        reg.track("cam2").record_received(0, 100);

        let snap = reg.snapshot();
        assert_eq!(snap.transport.frames_sent["cam1"], 2);
        assert_eq!(snap.transport.frames_received["cam2"], 1);
    }

    #[test]
    fn registry_reset_clears_everything() {
        let reg = MetricsRegistry::new();
        reg.track("cam1").record_sent();
        reg.record_observation(500);
        reg.record_rtt(1000);

        reg.reset();
        let snap = reg.snapshot();
        assert_eq!(snap.transport.frames_sent["cam1"], 0);
        assert_eq!(snap.sync.observations_emitted, 0);
        assert!(snap.rtt.rtt_us_last.is_none());
    }
}
