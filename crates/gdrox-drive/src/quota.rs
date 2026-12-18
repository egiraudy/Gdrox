// Copyright 2026 The Gdrox Contributors
// SPDX-License-Identifier: Apache-2.0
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

//! Google Drive quota governor and independent transfer bandwidth limiter.
//!
//! Enforces per-user Drive quota unit budgets (default 70% of 325,000 units/min),
//! adaptive transfer concurrency, exponential backoff with jitter (`min(2^n + jitter, 64s)`),
//! and optional download/upload speed caps in bytes/sec.

use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use gdrox_core::{FileId, RemoteError};
use rand::RngExt;
use tokio::sync::{Mutex as AsyncMutex, Notify, OwnedMutexGuard};

/// Configurable Drive quota unit costs (defaults match Google Drive Nov 2026 quota table).
#[derive(Debug, Clone)]
pub struct QuotaConfig {
    /// Allowed units per minute for this profile (default: 70% of 325,000 = 227,500).
    pub units_per_minute: u64,
    pub cost_metadata: u64,
    pub cost_write: u64,
    pub cost_list_or_changes: u64,
    pub cost_download_or_export: u64,
    pub initial_concurrency: usize,
    pub max_concurrency: usize,
    /// Minimum spacing between write calls in milliseconds (tunable write pacing; 0 = disabled).
    pub min_write_interval_ms: u64,
    /// Optional download speed limit in bytes/sec (`None` = unlimited).
    pub max_download_bytes_per_sec: Option<u64>,
    /// Optional upload speed limit in bytes/sec (`None` = unlimited).
    pub max_upload_bytes_per_sec: Option<u64>,
}

impl Default for QuotaConfig {
    fn default() -> Self {
        Self {
            units_per_minute: 227_500,
            cost_metadata: 5,
            cost_write: 50,
            cost_list_or_changes: 100,
            cost_download_or_export: 200,
            initial_concurrency: 8,
            max_concurrency: 12,
            min_write_interval_ms: 100,
            max_download_bytes_per_sec: None,
            max_upload_bytes_per_sec: None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum PriorityLane {
    ChangePolling = 0,
    UserInitiated = 1,
    MetadataWrites = 2,
    SmallFiles = 3,
    BulkTransfers = 4,
}

#[derive(Debug)]
struct TokenBucket {
    capacity: f64,
    tokens: f64,
    refill_per_sec: f64,
    last_refill: Instant,
}

impl TokenBucket {
    fn new(per_minute: u64) -> Self {
        let cap = per_minute as f64;
        Self {
            capacity: cap,
            tokens: cap,
            refill_per_sec: cap / 60.0,
            last_refill: Instant::now(),
        }
    }

    fn take_or_wait(&mut self, cost: u64, reserve_floor: f64) -> Duration {
        if self.refill_per_sec <= 0.0 || cost == 0 {
            return Duration::ZERO;
        }
        let now = Instant::now();
        let elapsed = now.duration_since(self.last_refill).as_secs_f64();
        self.tokens = (self.tokens + elapsed * self.refill_per_sec).min(self.capacity);
        self.last_refill = now;

        let needed = cost as f64;
        if reserve_floor == 0.0 {
            // Debit debt directly so concurrent high-priority callers stagger cleanly instead of
            // all clamping to 0.0 and transmitting simultaneously.
            self.tokens -= needed;
            if self.tokens >= 0.0 {
                Duration::ZERO
            } else {
                Duration::from_secs_f64(((-self.tokens) / self.refill_per_sec).max(0.01))
            }
        } else {
            // Tokens needed before taking: floor + cost, but never more than a full bucket, so a
            // request bigger than the space above the floor still succeeds and is charged in
            // full (going into debt, like the high-priority lanes) (#149).
            let target = (reserve_floor + needed).min(self.capacity);
            if self.tokens >= target {
                self.tokens -= needed;
                Duration::ZERO
            } else {
                // Sleep through the whole gap, including any debt high-priority lanes left
                // below the floor, instead of waking up again and again (#149).
                Duration::from_secs_f64(((target - self.tokens) / self.refill_per_sec).max(0.01))
            }
        }
    }
}

#[derive(Debug)]
struct BandwidthBucket {
    bytes_per_sec: Option<u64>,
    tokens: f64,
    last_refill: Instant,
}

impl BandwidthBucket {
    fn new(bytes_per_sec: Option<u64>) -> Self {
        let rate = bytes_per_sec.filter(|&v| v > 0);
        Self {
            bytes_per_sec: rate,
            tokens: rate.unwrap_or(0) as f64,
            last_refill: Instant::now(),
        }
    }

    fn set_limit(&mut self, bytes_per_sec: Option<u64>) {
        self.bytes_per_sec = bytes_per_sec.filter(|&v| v > 0);
        self.tokens = self.bytes_per_sec.unwrap_or(0) as f64;
        self.last_refill = Instant::now();
    }

    fn take_or_wait(&mut self, bytes: u64) -> Duration {
        let Some(rate) = self.bytes_per_sec else {
            return Duration::ZERO;
        };
        if rate == 0 || bytes == 0 {
            return Duration::ZERO;
        }
        let now = Instant::now();
        let elapsed = now.duration_since(self.last_refill).as_secs_f64();
        let cap = rate as f64;
        self.tokens = (self.tokens + elapsed * cap).min(cap);
        self.last_refill = now;

        // Debit into negative debt so concurrent transfers stagger sequentially instead of
        // sleeping in parallel and exceeding the cap by N×.
        self.tokens -= bytes as f64;
        if self.tokens >= 0.0 {
            Duration::ZERO
        } else {
            Duration::from_secs_f64((-self.tokens) / cap)
        }
    }
}

/// RAII permit holding one adaptive transfer concurrency slot.
pub struct TransferSlotGuard {
    state: Arc<Mutex<(usize, usize)>>,
    notify: Arc<Notify>,
}

impl Drop for TransferSlotGuard {
    fn drop(&mut self) {
        if let Ok(mut g) = self.state.lock() {
            g.0 = g.0.saturating_sub(1);
        }
        self.notify.notify_one();
    }
}

pub struct QuotaGovernor {
    pub config: QuotaConfig,
    unit_bucket: Mutex<TokenBucket>,
    download_bw: Mutex<BandwidthBucket>,
    upload_bw: Mutex<BandwidthBucket>,
    folder_write_locks: Mutex<HashMap<FileId, Arc<AsyncMutex<()>>>>,
    last_write_at: Mutex<Option<Instant>>,
    /// `(active_transfers, current_concurrency_limit)`
    concurrency_state: Arc<Mutex<(usize, usize)>>,
    concurrency_notify: Arc<Notify>,
    /// Successes since the concurrency limit last changed; updated under `concurrency_state`.
    success_streak: AtomicUsize,
    /// Set while backing off after a Drive rate-limit response.
    rate_limited_until: Mutex<Option<Instant>>,
}

impl QuotaGovernor {
    pub fn new(config: QuotaConfig) -> Self {
        let unit_bucket = TokenBucket::new(config.units_per_minute);
        let download_bw = BandwidthBucket::new(config.max_download_bytes_per_sec);
        let upload_bw = BandwidthBucket::new(config.max_upload_bytes_per_sec);
        let initial = config.initial_concurrency.max(1);
        Self {
            config,
            unit_bucket: Mutex::new(unit_bucket),
            download_bw: Mutex::new(download_bw),
            upload_bw: Mutex::new(upload_bw),
            folder_write_locks: Mutex::new(HashMap::new()),
            last_write_at: Mutex::new(None),
            concurrency_state: Arc::new(Mutex::new((0, initial))),
            concurrency_notify: Arc::new(Notify::new()),
            success_streak: AtomicUsize::new(0),
            rate_limited_until: Mutex::new(None),
        }
    }

    /// `(budget_used_percent, rate_limited_secs_remaining)` for status display.
    /// Budget use is how much of the per-minute unit bucket is currently drawn down.
    pub fn status(&self) -> (u8, u64) {
        let used = {
            let b = self.unit_bucket.lock().unwrap();
            let elapsed = b.last_refill.elapsed().as_secs_f64();
            let tokens = (b.tokens + elapsed * b.refill_per_sec).min(b.capacity);
            if b.capacity > 0.0 {
                ((1.0 - tokens / b.capacity) * 100.0)
                    .clamp(0.0, 100.0)
                    .round() as u8
            } else {
                0
            }
        };
        let limited = self
            .rate_limited_until
            .lock()
            .unwrap()
            .map_or(0, |t| t.saturating_duration_since(Instant::now()).as_secs());
        (used, limited)
    }

    /// Dynamically updates live download/upload bandwidth limits without restarting the agent.
    pub fn set_bandwidth_limits(
        &self,
        max_download_bytes_per_sec: Option<u64>,
        max_upload_bytes_per_sec: Option<u64>,
    ) {
        if let Ok(mut dl) = self.download_bw.lock() {
            dl.set_limit(max_download_bytes_per_sec);
        }
        if let Ok(mut ul) = self.upload_bw.lock() {
            ul.set_limit(max_upload_bytes_per_sec);
        }
    }

    /// Acquires `units` from the per-user quota bucket, preserving a 15% priority headroom
    /// for high-priority lanes (`ChangePolling`, `UserInitiated`, `MetadataWrites`) so bulk
    /// transfers can never starve change polling or interactive commands.
    pub async fn acquire_units(&self, units: u64, lane: PriorityLane) {
        let reserve_fraction = match lane {
            PriorityLane::ChangePolling
            | PriorityLane::UserInitiated
            | PriorityLane::MetadataWrites => 0.0,
            PriorityLane::SmallFiles => 0.10,
            PriorityLane::BulkTransfers => 0.15,
        };
        // Drive throttles per user: every lane waits out a recorded 429 back-off (#150).
        // Re-check after sleeping so a back-off extended mid-sleep is honored too.
        loop {
            let throttled = self
                .rate_limited_until
                .lock()
                .unwrap()
                .map(|t| t.saturating_duration_since(Instant::now()))
                .unwrap_or_default();
            if throttled.is_zero() {
                break;
            }
            tokio::time::sleep(throttled).await;
        }
        loop {
            let wait = {
                let mut bucket = self.unit_bucket.lock().unwrap();
                let floor = bucket.capacity * reserve_fraction;
                bucket.take_or_wait(units, floor)
            };
            if wait.is_zero() {
                return;
            }
            tokio::time::sleep(wait).await;
            // After waiting, retry on low-priority lanes; high-priority already accounted.
            if reserve_fraction == 0.0 {
                return;
            }
        }
    }

    /// Enforces write pacing (`min_write_interval_ms`) across mutating Drive API requests.
    pub async fn pace_write(&self) {
        if self.config.min_write_interval_ms == 0 {
            return;
        }
        let min_gap = Duration::from_millis(self.config.min_write_interval_ms);
        let sleep_dur = {
            let mut last = self.last_write_at.lock().unwrap();
            let now = Instant::now();
            let next_slot = match *last {
                Some(prev) => (prev + min_gap).max(now),
                None => now,
            };
            *last = Some(next_slot);
            next_slot.saturating_duration_since(now)
        };
        if !sleep_dur.is_zero() {
            tokio::time::sleep(sleep_dur).await;
        }
    }

    /// Throttles a downloaded byte chunk according to the user's configured download speed cap.
    pub async fn throttle_download_bytes(&self, bytes: u64) {
        let wait = self.download_bw.lock().unwrap().take_or_wait(bytes);
        if !wait.is_zero() {
            tokio::time::sleep(wait).await;
        }
    }

    /// Throttles an uploaded byte chunk according to the user's configured upload speed cap.
    pub async fn throttle_upload_bytes(&self, bytes: u64) {
        let wait = self.upload_bw.lock().unwrap().take_or_wait(bytes);
        if !wait.is_zero() {
            tokio::time::sleep(wait).await;
        }
    }

    /// Serializes writes targeting the same parent folder to avoid Drive folder contention.
    pub async fn acquire_folder_write_lock(&self, parent_id: &FileId) -> OwnedMutexGuard<()> {
        let lock = {
            let mut map = self.folder_write_locks.lock().unwrap();
            // Drop locks nobody holds or waits on, so the map stays as small as the folders
            // being written right now (#197).
            map.retain(|_, l| Arc::strong_count(l) > 1);
            map.entry(parent_id.clone())
                .or_insert_with(|| Arc::new(AsyncMutex::new(())))
                .clone()
        };
        lock.lock_owned().await
    }

    /// Folders with a lock entry right now (for tests).
    pub fn folder_lock_count(&self) -> usize {
        self.folder_write_locks.lock().unwrap().len()
    }

    /// The upload cap in bytes per second, if one is set.
    pub fn upload_cap(&self) -> Option<u64> {
        self.upload_bw.lock().unwrap().bytes_per_sec
    }

    /// Acquires one transfer slot governed by the live adaptive `concurrency_limit`.
    pub async fn acquire_transfer_slot(&self) -> TransferSlotGuard {
        loop {
            let notified = self.concurrency_notify.notified();
            tokio::pin!(notified);
            // Register waiter before inspecting state so a concurrent drop/notify_one
            // cannot be missed between unlocking and awaiting.
            notified.as_mut().enable();
            {
                let mut g = self.concurrency_state.lock().unwrap();
                if g.0 < g.1 {
                    g.0 += 1;
                    return TransferSlotGuard {
                        state: self.concurrency_state.clone(),
                        notify: self.concurrency_notify.clone(),
                    };
                }
            }
            notified.await;
        }
    }

    pub fn on_throttled(&self) {
        if let Ok(mut g) = self.concurrency_state.lock() {
            g.1 = (g.1 / 2).max(1);
            self.success_streak.store(0, Ordering::Relaxed);
        }
    }

    /// Additive increase: one more slot per `limit` successes in a row, about one step per round
    /// of transfers, so a halving after a 429 isn't undone within a few requests (#190).
    pub fn on_success(&self) {
        let grew = if let Ok(mut g) = self.concurrency_state.lock() {
            let streak = self.success_streak.fetch_add(1, Ordering::Relaxed) + 1;
            if streak >= g.1 && g.1 < self.config.max_concurrency {
                g.1 += 1;
                self.success_streak.store(0, Ordering::Relaxed);
                true
            } else {
                false
            }
        } else {
            false
        };
        if grew {
            self.concurrency_notify.notify_waiters();
        }
    }

    pub fn current_concurrency(&self) -> usize {
        self.concurrency_state.lock().unwrap().1
    }

    /// Computes retry backoff: honors `Retry-After` if present, else `min(2^attempt + jitter, 64s)`.
    pub fn retry_backoff(attempt: u32, retry_after_secs: Option<u64>) -> Duration {
        if let Some(secs) = retry_after_secs {
            return Duration::from_secs(secs.clamp(1, 120));
        }
        let exp = 1u64.checked_shl(attempt.min(6)).unwrap_or(64).min(64);
        let jitter_ms: u64 = rand::rng().random_range(0..1000);
        let total = Duration::from_secs(exp) + Duration::from_millis(jitter_ms);
        total.min(Duration::from_secs(64))
    }

    /// Records a throttling back-off; `acquire_units` holds every lane until it ends.
    pub fn note_rate_limited(&self, delay: Duration) {
        let until = Instant::now() + delay;
        let mut g = self.rate_limited_until.lock().unwrap();
        if g.is_none_or(|t| t < until) {
            *g = Some(until);
        }
    }

    /// Runs an async Drive operation with quota-governed retries on 429 / rate-limit 403 / 5xx.
    pub async fn run_with_retry<T, F, Fut>(
        &self,
        units: u64,
        lane: PriorityLane,
        max_attempts: u32,
        mut f: F,
    ) -> Result<T, RemoteError>
    where
        F: FnMut() -> Fut,
        Fut: std::future::Future<Output = Result<T, RemoteError>>,
    {
        for attempt in 0..max_attempts {
            self.acquire_units(units, lane).await;
            match f().await {
                Ok(val) => {
                    self.on_success();
                    return Ok(val);
                }
                Err(RemoteError::RateLimited {
                    retry_after_secs,
                    message,
                }) => {
                    self.on_throttled();
                    let delay = Self::retry_backoff(attempt, retry_after_secs);
                    self.note_rate_limited(delay);
                    if attempt + 1 >= max_attempts {
                        return Err(RemoteError::RateLimited {
                            retry_after_secs,
                            message,
                        });
                    }
                    tokio::time::sleep(delay).await;
                }
                Err(RemoteError::Transient { status, message }) => {
                    if attempt + 1 >= max_attempts {
                        return Err(RemoteError::Transient { status, message });
                    }
                    let delay = Self::retry_backoff(attempt, None);
                    tokio::time::sleep(delay).await;
                }
                Err(RemoteError::Transport(message)) => {
                    if attempt + 1 >= max_attempts {
                        return Err(RemoteError::Transport(message));
                    }
                    let delay = Self::retry_backoff(attempt, None);
                    tokio::time::sleep(delay).await;
                }
                Err(non_retryable) => return Err(non_retryable),
            }
        }
        unreachable!("max_attempts must be >= 1")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// #197: a folder's lock entry goes away once nobody holds it.
    #[tokio::test]
    async fn folder_locks_are_dropped_when_free() {
        let gov = QuotaGovernor::new(QuotaConfig::default());
        let a = gov.acquire_folder_write_lock(&FileId("a".into())).await;
        drop(gov.acquire_folder_write_lock(&FileId("b".into())).await);
        let _c = gov.acquire_folder_write_lock(&FileId("c".into())).await;
        assert_eq!(gov.folder_lock_count(), 2, "a (held) and c; b was pruned");
        drop(a);
        drop(gov.acquire_folder_write_lock(&FileId("d".into())).await);
        assert_eq!(gov.folder_lock_count(), 2, "c (held) and d");
    }

    /// #149: below the reserve floor (debt left by high-priority lanes), one sleep covers the
    /// whole gap; a request bigger than the space above the floor still completes.
    #[test]
    fn reserved_lane_waits_out_the_full_gap_and_never_livelocks() {
        let mut b = TokenBucket::new(600); // 10 units/s
        b.tokens = -50.0; // debt from the zero-reserve lanes
        let floor = 60.0;
        let wait = b.take_or_wait(10, floor);
        // Gap = 60 floor + 10 needed - (-50) = 120 units = 12 s (a little refill may land).
        assert!(
            wait.as_secs_f64() > 11.9 && wait.as_secs_f64() <= 12.0,
            "{wait:?}"
        );
        b.tokens += wait.as_secs_f64() * b.refill_per_sec;
        b.last_refill = Instant::now();
        assert_eq!(
            b.take_or_wait(10, floor),
            Duration::ZERO,
            "one sleep was enough"
        );

        // 580 units > capacity - floor (540): a full bucket serves it.
        let mut b = TokenBucket::new(600);
        assert_eq!(b.take_or_wait(580, floor), Duration::ZERO);
        // Larger than the whole bucket: completes once the bucket is full and is charged in full.
        let mut b = TokenBucket::new(600);
        assert_eq!(b.take_or_wait(900, floor), Duration::ZERO);
        assert!(b.tokens <= -299.0, "{}", b.tokens);
    }

    #[test]
    fn adaptive_concurrency_halves_on_throttle_and_recovers_slowly() {
        let gov = QuotaGovernor::new(QuotaConfig {
            initial_concurrency: 8,
            max_concurrency: 10,
            ..Default::default()
        });
        assert_eq!(gov.current_concurrency(), 8);
        gov.on_throttled();
        assert_eq!(gov.current_concurrency(), 4);
        gov.on_throttled();
        assert_eq!(gov.current_concurrency(), 2);
        gov.on_success();
        gov.on_success();
        assert_eq!(gov.current_concurrency(), 3);
    }

    /// #190: after a 429 halves the limit, fewer successes than the limit don't raise it; it
    /// grows by one per round, and a throttle mid-round starts the count again.
    #[test]
    fn concurrency_grows_one_step_per_round_of_successes() {
        let gov = QuotaGovernor::new(QuotaConfig {
            initial_concurrency: 8,
            max_concurrency: 12,
            ..Default::default()
        });
        gov.on_throttled();
        assert_eq!(gov.current_concurrency(), 4);
        for _ in 0..3 {
            gov.on_success();
        }
        assert_eq!(gov.current_concurrency(), 4, "3 successes < limit 4");
        gov.on_success();
        assert_eq!(gov.current_concurrency(), 5);
        for _ in 0..4 {
            gov.on_success();
        }
        assert_eq!(gov.current_concurrency(), 5, "the next step needs 5");
        gov.on_throttled();
        assert_eq!(gov.current_concurrency(), 2);
        gov.on_success();
        assert_eq!(
            gov.current_concurrency(),
            2,
            "the count restarted after the throttle"
        );
        gov.on_success();
        assert_eq!(gov.current_concurrency(), 3);
    }

    /// #190: a shorter back-off never cuts a longer one short.
    #[test]
    fn a_shorter_back_off_keeps_the_longer_one() {
        let gov = QuotaGovernor::new(QuotaConfig::default());
        gov.note_rate_limited(Duration::from_secs(60));
        gov.note_rate_limited(Duration::from_secs(2));
        assert!(gov.status().1 >= 58, "{:?}", gov.status());
    }

    #[test]
    fn retry_backoff_honors_retry_after_and_caps_at_64s() {
        assert_eq!(
            QuotaGovernor::retry_backoff(0, Some(15)),
            Duration::from_secs(15)
        );
        let capped = QuotaGovernor::retry_backoff(10, None);
        assert!(capped <= Duration::from_secs(64));
    }

    #[tokio::test]
    async fn adaptive_concurrency_slot_guard_enforces_live_halved_limit() {
        let gov = Arc::new(QuotaGovernor::new(QuotaConfig {
            initial_concurrency: 2,
            max_concurrency: 4,
            min_write_interval_ms: 0,
            ..Default::default()
        }));

        // Halve concurrency from 2 -> 1; only 1 transfer slot can now be held simultaneously.
        gov.on_throttled();
        assert_eq!(gov.current_concurrency(), 1);

        let slot1 = gov.acquire_transfer_slot().await;
        let blocked =
            tokio::time::timeout(Duration::from_millis(40), gov.acquire_transfer_slot()).await;
        assert!(blocked.is_err(), "second slot must block while limit == 1");

        // Growing concurrency on success wakes waiters immediately.
        gov.on_success();
        assert_eq!(gov.current_concurrency(), 2);
        let slot2 = tokio::time::timeout(Duration::from_millis(100), gov.acquire_transfer_slot())
            .await
            .expect("second slot should acquire once concurrency grows to 2");

        drop(slot1);
        drop(slot2);
    }

    #[tokio::test]
    async fn set_bandwidth_limits_updates_throttling_live() {
        let gov = QuotaGovernor::new(QuotaConfig::default());
        // Unlimited initially -> instant.
        let t0 = Instant::now();
        gov.throttle_download_bytes(10_000).await;
        assert!(t0.elapsed() < Duration::from_millis(20));

        // Dynamically set 200 KB/s -> draining initial bucket + 10 KB takes ~50ms.
        gov.set_bandwidth_limits(Some(200_000), None);
        gov.throttle_download_bytes(200_000).await; // consumes initial burst
        let t1 = Instant::now();
        gov.throttle_download_bytes(10_000).await;
        assert!(t1.elapsed() >= Duration::from_millis(35));

        // Dynamically clear limit -> instant again.
        gov.set_bandwidth_limits(None, None);
        let t2 = Instant::now();
        gov.throttle_download_bytes(1_000_000).await;
        assert!(t2.elapsed() < Duration::from_millis(20));
    }

    #[tokio::test]
    async fn run_with_retry_retries_transport_errors_before_succeeding() {
        let gov = QuotaGovernor::new(QuotaConfig::default());
        let mut attempts = 0u32;
        let out = gov
            .run_with_retry(1, PriorityLane::BulkTransfers, 3, || {
                attempts += 1;
                async move {
                    if attempts < 2 {
                        Err(RemoteError::Transport("connection reset by peer".into()))
                    } else {
                        Ok("ok")
                    }
                }
            })
            .await
            .expect("Transport errors must be retried instead of failing immediately");
        assert_eq!(out, "ok");
        assert_eq!(attempts, 2);
    }

    #[tokio::test]
    async fn bandwidth_bucket_enforces_cap_under_concurrent_transfers() {
        let gov = Arc::new(QuotaGovernor::new(QuotaConfig {
            max_download_bytes_per_sec: Some(200_000),
            ..Default::default()
        }));
        // Drain initial 1-second burst so subsequent requests must be rate-limited.
        gov.throttle_download_bytes(200_000).await;

        let t0 = Instant::now();
        let mut tasks = Vec::new();
        for _ in 0..4 {
            let g = gov.clone();
            tasks.push(tokio::spawn(async move {
                g.throttle_download_bytes(50_000).await;
            }));
        }
        for t in tasks {
            t.await.unwrap();
        }
        let elapsed = t0.elapsed();
        // 4 * 50 KB = 200 KB at 200 KB/s MUST take ~1.0s (not 0.25s in parallel!).
        assert!(
            elapsed >= Duration::from_millis(850),
            "concurrent transfers exceeded bandwidth cap: 200 KB finished in {elapsed:?}"
        );
    }

    #[tokio::test]
    async fn pace_write_staggers_concurrent_callers_without_saturation() {
        let gov = Arc::new(QuotaGovernor::new(QuotaConfig {
            min_write_interval_ms: 40,
            ..Default::default()
        }));
        let t0 = Instant::now();
        let mut tasks = Vec::new();
        for _ in 0..4 {
            let g = gov.clone();
            tasks.push(tokio::spawn(async move {
                g.pace_write().await;
            }));
        }
        for t in tasks {
            t.await.unwrap();
        }
        let elapsed = t0.elapsed();
        // 4 callers spaced by 40ms -> 0, 40, 80, 120ms (>= 105ms with timer slack).
        assert!(
            elapsed >= Duration::from_millis(105),
            "pace_write failed to stagger concurrent callers: elapsed {elapsed:?}"
        );
    }

    #[tokio::test]
    async fn units_per_minute_zero_does_not_panic() {
        let gov = QuotaGovernor::new(QuotaConfig {
            units_per_minute: 0,
            ..Default::default()
        });
        gov.acquire_units(50, PriorityLane::MetadataWrites).await;
    }

    #[tokio::test]
    async fn status_reports_budget_use_and_rate_limit_backoff() {
        let gov = QuotaGovernor::new(QuotaConfig {
            units_per_minute: 1_000,
            ..QuotaConfig::default()
        });
        assert_eq!(gov.status(), (0, 0));
        gov.acquire_units(500, PriorityLane::UserInitiated).await;
        let (used, limited) = gov.status();
        assert!((49..=50).contains(&used), "used={used}");
        assert_eq!(limited, 0);
        let res: Result<(), RemoteError> = gov
            .run_with_retry(0, PriorityLane::UserInitiated, 1, || async {
                Err(RemoteError::RateLimited {
                    retry_after_secs: Some(30),
                    message: "slow down".into(),
                })
            })
            .await;
        assert!(res.is_err());
        let (_, limited) = gov.status();
        assert!((29..=30).contains(&limited), "limited={limited}");
    }

    #[test]
    fn default_quota_config_allows_8_initial_concurrent_transfers() {
        let cfg = QuotaConfig::default();
        assert_eq!(cfg.initial_concurrency, 8);
        assert!(cfg.max_concurrency >= 8);
        assert_eq!(cfg.min_write_interval_ms, 100);
    }

    #[tokio::test]
    async fn acquire_units_waits_for_extended_rate_limit() {
        let gov = std::sync::Arc::new(QuotaGovernor::new(QuotaConfig {
            units_per_minute: 100_000,
            ..QuotaConfig::default()
        }));
        let start = Instant::now();
        *gov.rate_limited_until.lock().unwrap() = Some(start + Duration::from_millis(80));
        let gov_ext = gov.clone();
        let extender = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(30)).await;
            *gov_ext.rate_limited_until.lock().unwrap() = Some(start + Duration::from_millis(200));
        });
        gov.acquire_units(1, PriorityLane::MetadataWrites).await;
        extender.await.unwrap();
        let elapsed = start.elapsed();
        assert!(
            elapsed >= Duration::from_millis(190),
            "returned before extended deadline: {elapsed:?}"
        );
    }
}
