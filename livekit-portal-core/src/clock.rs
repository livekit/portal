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

use std::collections::VecDeque;

use crate::metrics::TimeSyncMetrics;
use crate::types::TimeSyncSource;

const PING_KIND: u8 = 0;
const PONG_KIND: u8 = 1;
const PING_LEN: usize = 1 + 4 + 8;
const PONG_LEN: usize = 1 + 4 + 8 + 8 + 8;

const WINDOW_US: u64 = 10_000_000;
/// Enough for the min-rtt pick to skip an unlucky first sample.
pub const MIN_SAMPLES_TO_SYNC: usize = 4;
const JUMP_THRESHOLD_US: u64 = 1_000_000;
const RESYNC_RUN: usize = 30;
/// Jump candidates within this distance of each other count as agreeing.
const JUMP_AGREEMENT_US: u64 = 100_000;
/// A backward correction removes at most `elapsed / SLEW_DIVISOR` per step,
/// so the clock keeps running at no less than 95% of real speed.
const SLEW_DIVISOR: u64 = 20;
/// Further behind than this, the clock runs at half speed instead, so 1 s takes ~2 s to
/// absorb, not ~20 s. Past `JUMP_THRESHOLD_US` it is another timeline and steps.
const FAST_SLEW_ABOVE_US: u64 = 100_000;
const FAST_SLEW_DIVISOR: u64 = 2;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClockPacket {
    Ping { seq: u32, t1: u64 },
    Pong { seq: u32, t1: u64, t2: u64, t3: u64 },
}

impl ClockPacket {
    pub fn encode(&self) -> Vec<u8> {
        match *self {
            ClockPacket::Ping { seq, t1 } => {
                let mut buf = Vec::with_capacity(PING_LEN);
                buf.push(PING_KIND);
                buf.extend_from_slice(&seq.to_le_bytes());
                buf.extend_from_slice(&t1.to_le_bytes());
                buf
            }
            ClockPacket::Pong { seq, t1, t2, t3 } => {
                let mut buf = Vec::with_capacity(PONG_LEN);
                buf.push(PONG_KIND);
                buf.extend_from_slice(&seq.to_le_bytes());
                buf.extend_from_slice(&t1.to_le_bytes());
                buf.extend_from_slice(&t2.to_le_bytes());
                buf.extend_from_slice(&t3.to_le_bytes());
                buf
            }
        }
    }

    pub fn decode(payload: &[u8]) -> Option<Self> {
        let (&kind, rest) = payload.split_first()?;
        match (kind, payload.len()) {
            (PING_KIND, PING_LEN) => {
                Some(ClockPacket::Ping { seq: read_u32(rest, 0), t1: read_u64(rest, 4) })
            }
            (PONG_KIND, PONG_LEN) => Some(ClockPacket::Pong {
                seq: read_u32(rest, 0),
                t1: read_u64(rest, 4),
                t2: read_u64(rest, 12),
                t3: read_u64(rest, 20),
            }),
            _ => None,
        }
    }
}

fn read_u32(buf: &[u8], at: usize) -> u32 {
    u32::from_le_bytes(buf[at..at + 4].try_into().expect("length checked by decode"))
}

fn read_u64(buf: &[u8], at: usize) -> u64 {
    u64::from_le_bytes(buf[at..at + 8].try_into().expect("length checked by decode"))
}

/// `offset_us` is robot clock minus local clock.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Sample {
    pub offset_us: i64,
    pub rtt_us: u64,
    /// Local receive time (`t4`), to age samples out of the window.
    pub at_us: u64,
}

/// `t1` ping sent (local), `t2` ping received (robot), `t3` pong sent (robot), `t4` pong received
/// (local).
#[derive(Debug, Clone, Copy)]
pub struct Exchange {
    pub t1: u64,
    pub t2: u64,
    pub t3: u64,
    pub t4: u64,
}

impl TryFrom<Exchange> for Sample {
    type Error = ();

    /// Fails when the robot claims to have held the ping longer than the round trip took.
    fn try_from(e: Exchange) -> Result<Self, ()> {
        let round_trip = e.t4.checked_sub(e.t1).ok_or(())?;
        let robot_hold = e.t3.checked_sub(e.t2).ok_or(())?;
        let rtt_us = round_trip.checked_sub(robot_hold).ok_or(())?;
        let offset_us =
            ((e.t2 as i128 - e.t1 as i128) + (e.t3 as i128 - e.t4 as i128)).div_euclid(2) as i64;
        Ok(Sample { offset_us, rtt_us, at_us: e.t4 })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EstimatorEvent {
    Pending,
    Synced,
    Updated,
    /// Implied an implausible jump and was ignored.
    Rejected,
    /// Enough consecutive samples agreed on a jump that the timeline moved.
    Resynced,
}

#[derive(Debug, Default)]
pub struct OffsetEstimator {
    window: VecDeque<Sample>,
    synced: bool,
    /// Consecutive samples that each implied a jump and agree with each other.
    jump_run: Vec<Sample>,
    resyncs: u64,
    samples_rejected: u64,
}

impl OffsetEstimator {
    pub fn push(&mut self, sample: Sample) -> EstimatorEvent {
        let Some(best) = self.best() else {
            self.admit(sample);
            return self.pending_or_synced();
        };
        if best.offset_us.abs_diff(sample.offset_us) <= JUMP_THRESHOLD_US {
            self.jump_run.clear();
            self.admit(sample);
            return self.pending_or_synced();
        }

        let agrees = self
            .jump_run
            .first()
            .is_none_or(|first| first.offset_us.abs_diff(sample.offset_us) <= JUMP_AGREEMENT_US);
        if !agrees {
            self.jump_run.clear();
        }
        self.jump_run.push(sample);
        if self.jump_run.len() < RESYNC_RUN {
            self.samples_rejected += 1;
            return EstimatorEvent::Rejected;
        }

        self.window = self.jump_run.drain(..).collect();
        self.resyncs += 1;
        self.synced = true;
        EstimatorEvent::Resynced
    }

    pub fn offset_us(&self) -> Option<i64> {
        self.synced.then(|| self.best()).flatten().map(|s| s.offset_us)
    }

    /// The true offset lies within half the round trip of the sample it came from.
    pub fn uncertainty_us(&self) -> Option<u64> {
        self.synced.then(|| self.best()).flatten().map(|s| s.rtt_us.div_ceil(2))
    }

    pub fn is_synced(&self) -> bool {
        self.synced
    }

    pub fn resyncs(&self) -> u64 {
        self.resyncs
    }

    pub fn samples_rejected(&self) -> u64 {
        self.samples_rejected
    }

    fn admit(&mut self, sample: Sample) {
        self.window.push_back(sample);
        let horizon = sample.at_us.saturating_sub(WINDOW_US);
        while self.window.front().is_some_and(|s| s.at_us < horizon) {
            self.window.pop_front();
        }
    }

    fn pending_or_synced(&mut self) -> EstimatorEvent {
        match (self.synced, self.window.len() >= MIN_SAMPLES_TO_SYNC) {
            (true, _) => EstimatorEvent::Updated,
            (false, true) => {
                self.synced = true;
                EstimatorEvent::Synced
            }
            (false, false) => EstimatorEvent::Pending,
        }
    }

    fn best(&self) -> Option<Sample> {
        self.window.iter().min_by_key(|s| s.rtt_us).copied()
    }
}

/// Forward corrections apply at once; backward ones are absorbed gradually, so time never runs
/// backwards or stands still on one timeline.
#[derive(Debug, Default)]
pub struct MonotonicClock {
    applied_offset_us: i64,
    target_offset_us: i64,
    last_raw_us: Option<u64>,
    last_out_us: Option<u64>,
    synced: bool,
}

impl MonotonicClock {
    /// The first target applies at once either way: until then the clock is local time, another
    /// timeline, so it switches in one step rather than stamping ahead of the robot while it slews.
    /// The same for a target far behind: a restarted robot, or one whose clock was set back.
    pub fn set_target(&mut self, offset_us: i64) {
        self.target_offset_us = offset_us;
        let behind = self.applied_offset_us.saturating_sub(offset_us);
        if !self.synced || behind > JUMP_THRESHOLD_US as i64 {
            self.synced = true;
            self.applied_offset_us = offset_us;
            self.last_out_us = None;
        } else if offset_us > self.applied_offset_us {
            self.applied_offset_us = offset_us;
        }
    }

    /// Never repeats, and goes backwards only when it changes timeline: at the first sync, and
    /// when the robot's clock turns out more than `JUMP_THRESHOLD_US` behind.
    pub fn now(&mut self, raw_us: u64) -> u64 {
        let candidate = self.estimate(raw_us);
        let out = self.last_out_us.map_or(candidate, |last| candidate.max(last + 1));
        self.last_out_us = Some(out);
        out
    }

    /// For local measurements such as receive times. Unlike `now`, not bumped to stay unique.
    pub fn estimate(&mut self, raw_us: u64) -> u64 {
        let elapsed = self.last_raw_us.map_or(0, |last| raw_us.saturating_sub(last));
        let behind = self.applied_offset_us - self.target_offset_us;
        let mut step = 0;
        if behind > 0 {
            let divisor = match behind as u64 > FAST_SLEW_ABOVE_US {
                true => FAST_SLEW_DIVISOR,
                false => SLEW_DIVISOR,
            };
            step = (elapsed / divisor).min(behind as u64) as i64;
            self.applied_offset_us -= step;
        }
        // Time too short to step by is left to add up, or reading often would never slew.
        if behind <= 0 || step > 0 || self.last_raw_us.is_none() {
            self.last_raw_us = Some(raw_us);
        }
        raw_us.saturating_add_signed(self.applied_offset_us)
    }

    /// Lags the target while slewing back.
    pub fn applied_offset_us(&self) -> i64 {
        self.applied_offset_us
    }
}

/// Fast until synced, since `connect` waits for the first sync.
const UNSYNCED_PING_INTERVAL_US: u64 = 50_000;
/// 2 s at the unsynced rate. A pong for an older ping is dropped; its round trip would be useless.
const OUTSTANDING_PINGS: usize = 40;
const SYNCED_PING_INTERVAL_US: u64 = 1_000_000;

pub struct ClockOptions {
    /// True on the robot: its clock is the timeline, so it is synced from the start.
    pub is_reference: bool,
    pub source: TimeSyncSource,
}

/// Nothing here reads a clock: raw local time comes from the driver. Outlives connections so `now`
/// stays continuous across a reconnect.
pub struct ClockSync {
    options: ClockOptions,
    clock: MonotonicClock,
    estimator: OffsetEstimator,
    /// A different robot means a different timeline, so the estimator starts over.
    robot_identity: Option<String>,
    next_ping_us: Option<u64>,
    seq: u32,
    /// `(seq, t1)` of recent pings. Every peer may hear the robot's pongs and the wire carries no
    /// addressee, so a pong counts only if it answers one of these.
    outstanding: VecDeque<(u32, u64)>,
}

impl ClockSync {
    pub fn new(options: ClockOptions) -> Self {
        let estimator = match options.is_reference {
            true => OffsetEstimator { synced: true, ..Default::default() },
            false => OffsetEstimator::default(),
        };
        Self {
            options,
            clock: MonotonicClock::default(),
            estimator,
            robot_identity: None,
            next_ping_us: None,
            seq: 0,
            outstanding: VecDeque::with_capacity(OUTSTANDING_PINGS),
        }
    }

    pub fn now(&mut self, raw_us: u64) -> u64 {
        self.clock.now(raw_us)
    }

    /// Applied or not. Drives the ping rate.
    pub fn has_estimate(&self) -> bool {
        self.estimator.is_synced()
    }

    /// Always on the robot and with `TimeSyncSource::System`, else once the first estimate lands.
    pub fn is_synced(&self) -> bool {
        self.options.is_reference
            || self.options.source == TimeSyncSource::System
            || self.estimator.is_synced()
    }

    pub fn metrics(&self) -> TimeSyncMetrics {
        TimeSyncMetrics {
            source: self.options.source,
            synced: self.is_synced(),
            offset_us: self.clock.applied_offset_us(),
            uncertainty_us: match (self.options.is_reference, self.options.source) {
                (true, _) => Some(0),
                // Nothing is applied, so Portal can't bound the host clock's error.
                (false, TimeSyncSource::System) => None,
                (false, TimeSyncSource::Portal) => self.estimator.uncertainty_us(),
            },
            measured_offset_us: match self.options.is_reference {
                true => None,
                false => self.estimator.offset_us(),
            },
            resyncs: self.estimator.resyncs(),
            samples_rejected: self.estimator.samples_rejected(),
        }
    }

    pub fn reset_counters(&mut self) {
        self.estimator.resyncs = 0;
        self.estimator.samples_rejected = 0;
    }

    /// Keeps the applied offset, so `now` stays continuous. Starting over lets a restarted robot's
    /// new clock in instead of rejecting the jump.
    pub fn restart(&mut self) {
        self.estimator = OffsetEstimator::default();
        self.robot_identity = None;
    }

    pub fn start_pinging(&mut self, now_us: u64) {
        if self.options.is_reference {
            return;
        }
        self.restart();
        self.seq = 0;
        self.outstanding.clear();
        self.next_ping_us = Some(now_us);
    }

    pub fn stop_pinging(&mut self) {
        self.next_ping_us = None;
    }

    pub fn next_ping_us(&self) -> Option<u64> {
        self.next_ping_us
    }

    /// Advances the schedule whether or not there is a robot to ping.
    pub fn poll_ping(&mut self, now_us: u64, robot: Option<&str>) -> Option<(ClockPacket, String)> {
        let next = self.next_ping_us.filter(|next| now_us >= *next)?;
        let seq = self.seq;
        self.seq = self.seq.wrapping_add(1);
        let interval = match self.has_estimate() {
            true => SYNCED_PING_INTERVAL_US,
            false => UNSYNCED_PING_INTERVAL_US,
        };
        // After a long pause, not one ping per interval missed.
        self.next_ping_us = Some((next + interval).max(now_us));
        let robot = robot?;
        if self.outstanding.len() == OUTSTANDING_PINGS {
            self.outstanding.pop_front();
        }
        self.outstanding.push_back((seq, now_us));
        Some((ClockPacket::Ping { seq, t1: now_us }, robot.to_string()))
    }

    /// Each ping is claimed once, so a duplicated pong doesn't count twice.
    pub fn claim_pong(&mut self, seq: u32, t1: u64) -> bool {
        let Some(i) = self.outstanding.iter().position(|p| *p == (seq, t1)) else {
            return false;
        };
        self.outstanding.remove(i);
        true
    }

    pub fn record(&mut self, robot_identity: &str, sample: Sample) -> EstimatorEvent {
        if self.robot_identity.as_deref() != Some(robot_identity) {
            self.estimator = OffsetEstimator::default();
            self.robot_identity = Some(robot_identity.to_string());
        }
        let event = self.estimator.push(sample);
        // In system mode the estimate is only measured, never applied.
        if self.options.source == TimeSyncSource::Portal
            && let Some(offset) = self.estimator.offset_us()
        {
            self.clock.set_target(offset);
        }
        event
    }

    /// In system mode the host clock is already trusted, so there is nothing to announce.
    pub fn announces_sync(&self) -> bool {
        self.options.source != TimeSyncSource::System
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MS: u64 = 1_000;
    const S: u64 = 1_000_000;

    fn exchange(t1: u64, offset: i64, up: u64, down: u64, hold: u64) -> Sample {
        let t2 = (t1 + up).saturating_add_signed(offset);
        let t3 = t2 + hold;
        let t4 = t1 + up + hold + down;
        Sample::try_from(Exchange { t1, t2, t3, t4 }).expect("consistent exchange")
    }

    fn synced_estimator(offset: i64) -> (OffsetEstimator, u64) {
        let mut est = OffsetEstimator::default();
        let mut t = 100 * S;
        for _ in 0..MIN_SAMPLES_TO_SYNC {
            est.push(exchange(t, offset, 5 * MS, 5 * MS, 0));
            t += 250 * MS;
        }
        assert!(est.is_synced());
        (est, t)
    }

    #[test]
    fn packet_roundtrip() {
        let ping = ClockPacket::Ping { seq: 7, t1: 123_456 };
        let pong = ClockPacket::Pong { seq: u32::MAX, t1: 1, t2: u64::MAX, t3: 3 };
        assert_eq!(ClockPacket::decode(&ping.encode()), Some(ping));
        assert_eq!(ClockPacket::decode(&pong.encode()), Some(pong));
    }

    #[test]
    fn malformed_packets_are_ignored() {
        assert_eq!(ClockPacket::decode(&[]), None);
        assert_eq!(ClockPacket::decode(&[PING_KIND; PONG_LEN]), None);
        assert_eq!(ClockPacket::decode(&[PONG_KIND; PING_LEN]), None);
        assert_eq!(ClockPacket::decode(&[9; PING_LEN]), None);

        let mut x: u64 = 0x9E37_79B9_7F4A_7C15;
        for _ in 0..10_000 {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            let len = (x % 40) as usize;
            let bytes: Vec<u8> = (0..len).map(|i| (x >> (i % 8 * 8)) as u8).collect();
            let _ = ClockPacket::decode(&bytes);
        }
    }

    #[test]
    fn symmetric_delay_gives_exact_offset() {
        let s = exchange(10 * S, 5 * S as i64, 20 * MS, 20 * MS, MS);
        assert_eq!(s.offset_us, 5 * S as i64);
        assert_eq!(s.rtt_us, 40 * MS);

        let s = exchange(10 * S, -3 * S as i64, 7 * MS, 7 * MS, 0);
        assert_eq!(s.offset_us, -3 * S as i64);
    }

    #[test]
    fn asymmetric_delay_stays_within_uncertainty() {
        let mut est = OffsetEstimator::default();
        let offset = 2 * S as i64;
        for i in 0..MIN_SAMPLES_TO_SYNC as u64 {
            est.push(exchange(10 * S + i * 250 * MS, offset, 30 * MS, 2 * MS, 0));
        }
        let error = est.offset_us().expect("synced").abs_diff(offset);
        assert!(error <= est.uncertainty_us().expect("synced"));
    }

    #[test]
    fn inconsistent_exchange_is_rejected() {
        let e = Exchange { t1: 100, t2: 1_000, t3: 5_000, t4: 200 };
        assert!(Sample::try_from(e).is_err());
        let e = Exchange { t1: 200, t2: 0, t3: 0, t4: 100 };
        assert!(Sample::try_from(e).is_err());
    }

    #[test]
    fn syncs_after_min_samples() {
        let mut est = OffsetEstimator::default();
        for i in 0..MIN_SAMPLES_TO_SYNC as u64 - 1 {
            assert_eq!(est.push(exchange(i * 250 * MS, 0, MS, MS, 0)), EstimatorEvent::Pending);
            assert_eq!(est.offset_us(), None);
        }
        assert_eq!(est.push(exchange(S, 0, MS, MS, 0)), EstimatorEvent::Synced);
        assert_eq!(est.push(exchange(2 * S, 0, MS, MS, 0)), EstimatorEvent::Updated);
    }

    #[test]
    fn uses_smallest_rtt_sample_in_window() {
        let mut est = OffsetEstimator::default();
        est.push(exchange(0, 1_000, 40 * MS, 10 * MS, 0));
        est.push(exchange(S, 2_000, 2 * MS, 2 * MS, 0));
        est.push(exchange(2 * S, 3_000, 30 * MS, 30 * MS, 0));
        est.push(exchange(3 * S, 4_000, 20 * MS, 20 * MS, 0));
        assert_eq!(est.offset_us(), Some(2_000));
        assert_eq!(est.uncertainty_us(), Some(2 * MS));
    }

    #[test]
    fn old_samples_leave_the_window() {
        let mut est = OffsetEstimator::default();
        est.push(exchange(0, 1_000, MS, MS, 0));
        for i in 1..=4 {
            est.push(exchange(i * 3 * S, 9_000, 10 * MS, 10 * MS, 0));
        }
        assert_eq!(est.offset_us(), Some(9_000));
    }

    #[test]
    fn single_jump_is_rejected() {
        let (mut est, t) = synced_estimator(0);
        assert_eq!(est.push(exchange(t, 5 * S as i64, MS, MS, 0)), EstimatorEvent::Rejected);
        assert_eq!(est.samples_rejected(), 1);
        assert_eq!(est.offset_us(), Some(0));
    }

    #[test]
    fn agreeing_jumps_resync() {
        let (mut est, mut t) = synced_estimator(0);
        let jumped = 5 * S as i64;
        for i in 0..RESYNC_RUN - 1 {
            let jitter = (i as i64 % 3) * 10 * MS as i64;
            assert_eq!(est.push(exchange(t, jumped + jitter, MS, MS, 0)), EstimatorEvent::Rejected);
            t += S;
        }
        assert_eq!(est.push(exchange(t, jumped, MS, MS, 0)), EstimatorEvent::Resynced);
        assert_eq!(est.resyncs(), 1);
        assert_eq!(est.offset_us().map(|o| o.abs_diff(jumped) <= 20 * MS), Some(true));
    }

    #[test]
    fn a_normal_sample_breaks_the_jump_run() {
        let (mut est, mut t) = synced_estimator(0);
        for _ in 0..RESYNC_RUN - 1 {
            est.push(exchange(t, 5 * S as i64, MS, MS, 0));
            t += S;
        }
        assert_eq!(est.push(exchange(t, 0, MS, MS, 0)), EstimatorEvent::Updated);
        t += S;
        assert_eq!(est.push(exchange(t, 5 * S as i64, MS, MS, 0)), EstimatorEvent::Rejected);
        assert_eq!(est.resyncs(), 0);
    }

    #[test]
    fn disagreeing_jumps_do_not_resync() {
        let (mut est, mut t) = synced_estimator(0);
        for i in 0..RESYNC_RUN * 2 {
            let offset = if i % 2 == 0 { 5 * S as i64 } else { -5 * S as i64 };
            assert_eq!(est.push(exchange(t, offset, MS, MS, 0)), EstimatorEvent::Rejected);
            t += S;
        }
        assert_eq!(est.resyncs(), 0);
    }

    #[test]
    fn clock_never_repeats() {
        let mut clock = MonotonicClock::default();
        let a = clock.now(1_000);
        let b = clock.now(1_000);
        let c = clock.now(999);
        assert!(a < b && b < c);
    }

    #[test]
    fn forward_correction_applies_immediately() {
        let mut clock = MonotonicClock::default();
        clock.now(1_000);
        clock.set_target(5 * S as i64);
        assert_eq!(clock.now(1_001), 1_001 + 5 * S);
    }

    #[test]
    fn first_backward_correction_applies_immediately() {
        let mut fresh = MonotonicClock::default();
        fresh.set_target(-5 * S as i64);
        assert_eq!(fresh.now(10 * S), 5 * S);

        let mut already_read = MonotonicClock::default();
        already_read.estimate(10 * S);
        already_read.now(10 * S);
        already_read.set_target(-5 * S as i64);
        assert_eq!(already_read.now(10 * S + 1), 5 * S + 1);
    }

    #[test]
    fn later_backward_correction_is_slewed() {
        let mut clock = MonotonicClock::default();
        clock.set_target(0);
        let before = clock.now(10 * S);
        clock.set_target(-(S as i64));
        assert!(clock.now(10 * S + 1) > before);
        assert_eq!(clock.applied_offset_us(), 0);
    }

    #[test]
    fn a_clock_far_behind_is_another_timeline_and_steps() {
        let mut clock = MonotonicClock::default();
        clock.set_target(0);
        clock.now(600 * S);
        // A robot that restarted with its clock 5 minutes back.
        clock.set_target(-300 * S as i64);
        assert_eq!(clock.now(600 * S + 1), 300 * S + 1);
    }

    fn absorb(behind: u64, min_speed_pct: u64) -> u64 {
        let mut clock = MonotonicClock::default();
        clock.set_target(behind as i64);
        let mut raw = 100 * S;
        let mut last = clock.now(raw);
        clock.set_target(0);

        let step = 10 * MS;
        let mut elapsed = 0;
        while clock.applied_offset_us() > 0 {
            raw += step;
            elapsed += step;
            let out = clock.now(raw);
            assert!(out - last >= step * min_speed_pct / 100, "clock ran too slow");
            last = out;
            assert!(elapsed <= 60 * S, "never caught up");
        }
        raw += step;
        assert_eq!(clock.now(raw), raw);
        elapsed
    }

    #[test]
    fn a_backward_correction_is_absorbed_however_often_the_clock_is_read() {
        let mut clock = MonotonicClock::default();
        clock.set_target(50 * MS as i64);
        clock.now(100 * S);
        clock.set_target(0);
        // Read every 5 us for 2 s: each step alone rounds to nothing.
        for i in 1..=400_000 {
            clock.now(100 * S + i * 5);
        }
        assert_eq!(clock.applied_offset_us(), 0);
    }

    #[test]
    fn small_backward_correction_is_absorbed_gradually() {
        let elapsed = absorb(50 * MS, 95);
        assert!((950 * MS..=1_050 * MS).contains(&elapsed), "{elapsed}");
    }

    #[test]
    fn large_backward_correction_is_absorbed_at_half_speed() {
        // ~1.8 s at half speed down to 100 ms, then ~2 s at 95%.
        let elapsed = absorb(S, 50);
        assert!((3 * S..=5 * S).contains(&elapsed), "{elapsed}");
    }

    fn clock(is_reference: bool, source: TimeSyncSource) -> ClockSync {
        ClockSync::new(ClockOptions { is_reference, source })
    }

    #[test]
    fn a_late_wake_does_not_ping_for_every_missed_interval() {
        let mut clock = clock(false, TimeSyncSource::Portal);
        clock.start_pinging(0);
        assert!(clock.poll_ping(60 * S, Some("robot")).is_some());
        assert!(clock.next_ping_us().is_some_and(|next| next >= 60 * S));
    }

    #[test]
    fn reference_clock_starts_synced() {
        let robot = clock(true, TimeSyncSource::Portal);
        assert!(robot.metrics().synced);
        assert_eq!(robot.metrics().uncertainty_us, Some(0));
        let operator = clock(false, TimeSyncSource::Portal);
        assert!(!operator.metrics().synced);
        assert_eq!(operator.metrics().uncertainty_us, None);
    }

    #[test]
    fn new_robot_restarts_estimate() {
        let mut clock = clock(false, TimeSyncSource::Portal);
        for i in 0..MIN_SAMPLES_TO_SYNC as u64 {
            clock.record("robot-a", exchange(i * 250 * MS, 2 * S as i64, MS, MS, 0));
        }
        assert!(clock.has_estimate());
        let event = clock.record("robot-b", exchange(2 * S, 7 * S as i64, MS, MS, 0));
        assert_eq!(event, EstimatorEvent::Pending);
        assert!(!clock.has_estimate());
    }

    #[test]
    fn system_mode_measures_but_does_not_apply() {
        let mut clock = clock(false, TimeSyncSource::System);
        let m = clock.metrics();
        assert!(m.synced, "system mode trusts the host clock from the start");
        assert_eq!((m.uncertainty_us, m.measured_offset_us), (None, None));

        for i in 0..MIN_SAMPLES_TO_SYNC as u64 {
            clock.record("robot", exchange(i * 250 * MS, 3 * S as i64, MS, MS, 0));
        }
        let m = clock.metrics();
        assert_eq!(m.offset_us, 0);
        assert_eq!(m.measured_offset_us, Some(3 * S as i64));
        assert_eq!(clock.now(50 * S), 50 * S, "system mode reads the host clock unshifted");
        assert!(!clock.announces_sync());
    }

    #[test]
    fn portal_mode_applies_the_estimate() {
        let mut clock = clock(false, TimeSyncSource::Portal);
        for i in 0..MIN_SAMPLES_TO_SYNC as u64 {
            clock.record("robot", exchange(i * 250 * MS, 3 * S as i64, MS, MS, 0));
        }
        let m = clock.metrics();
        assert_eq!((m.offset_us, m.measured_offset_us), (3 * S as i64, Some(3 * S as i64)));
    }

    #[test]
    fn pings_twenty_times_a_second_until_synced_then_once_a_second() {
        let mut clock = clock(false, TimeSyncSource::Portal);
        let start = 10 * S;
        clock.start_pinging(start);
        assert_eq!(
            clock.poll_ping(start, Some("robot")),
            Some((ClockPacket::Ping { seq: 0, t1: start }, "robot".into()))
        );
        assert_eq!(clock.poll_ping(start + 49 * MS, Some("robot")), None);
        assert_eq!(clock.next_ping_us(), Some(start + 50 * MS));
        for i in 0..MIN_SAMPLES_TO_SYNC as u64 {
            clock.record("robot", exchange(start + i * MS, 0, MS, MS, 0));
        }
        assert!(clock.poll_ping(start + 50 * MS, Some("robot")).is_some());
        assert_eq!(clock.next_ping_us(), Some(start + 1_050 * MS));
    }

    #[test]
    fn schedule_advances_without_a_robot() {
        let mut clock = clock(false, TimeSyncSource::Portal);
        clock.start_pinging(0);
        assert_eq!(clock.poll_ping(0, None), None);
        assert_eq!(clock.next_ping_us(), Some(50 * MS));
        let (packet, _) = clock.poll_ping(50 * MS, Some("robot")).expect("ping");
        assert_eq!(packet, ClockPacket::Ping { seq: 1, t1: 50 * MS });
    }

    #[test]
    fn the_robot_never_pings() {
        let mut clock = clock(true, TimeSyncSource::Portal);
        clock.start_pinging(0);
        assert_eq!(clock.next_ping_us(), None);
        assert_eq!(clock.poll_ping(S, Some("robot")), None);
    }

    #[test]
    fn only_pongs_to_our_own_pings_count() {
        let mut clock = clock(false, TimeSyncSource::Portal);
        clock.start_pinging(0);
        let (ClockPacket::Ping { seq, t1 }, _) = clock.poll_ping(0, Some("robot")).expect("ping")
        else {
            panic!("expected a ping");
        };
        assert!(!clock.claim_pong(seq, t1 + 1), "another peer's ping");
        assert!(clock.claim_pong(seq, t1));
        assert!(!clock.claim_pong(seq, t1), "a duplicate counts once");
    }

    #[test]
    fn only_recent_pings_are_remembered() {
        let mut clock = clock(false, TimeSyncSource::Portal);
        clock.start_pinging(0);
        let mut pings = Vec::new();
        for i in 0..=OUTSTANDING_PINGS as u64 {
            let at = clock.next_ping_us().expect("scheduled");
            let (ClockPacket::Ping { seq, t1 }, _) = clock.poll_ping(at, Some("r")).expect("ping")
            else {
                panic!("expected a ping");
            };
            pings.push((seq, t1, i));
        }
        let (seq, t1, _) = pings[0];
        assert!(!clock.claim_pong(seq, t1), "the oldest was forgotten");
        let (seq, t1, _) = pings[OUTSTANDING_PINGS];
        assert!(clock.claim_pong(seq, t1));
    }
}
