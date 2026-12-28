#![forbid(unsafe_code)]

pub(crate) mod metrics;

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use tokio::sync::{mpsc, watch, Notify};

use crate::ffi::{payload_bytes, Engine, EngineLimitsPatch, TrimMode};

use self::metrics::{read_system_memory_mb, SystemMemMb};

const REGULATOR_TICK: Duration = Duration::from_secs(5);
const IDLE_GRACE: Duration = Duration::from_secs(45);
const STEP_MB: u64 = 16;
const GROWTH_TICKS_REQUIRED: u8 = 2;
const HOLD_LOW_SEC: u64 = 60;
const HOLD_CRITICAL_SEC: u64 = 180;
const TRIM_CRITICAL_LEVEL: i32 = 15;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct RamPolicy {
    pub(crate) is_android: bool,
    pub(crate) base_mb: u64,
    pub(crate) burst_cap_mb: u64,
    pub(crate) reserve_mb: u64,
    pub(crate) max_readahead_mb: u64,
}

impl RamPolicy {
    pub(crate) fn compute(
        is_android: bool,
        override_burst_cap_mb: Option<u64>,
        system: Option<SystemMemMb>,
    ) -> Self {
        let base_mb = if is_android { 32 } else { 64 };
        let max_readahead_mb = if is_android { 32 } else { 64 };
        let effective_total = system.map_or(if is_android { 1024 } else { 2048 }, |m| m.total_mb);
        let default_burst = if is_android {
            (effective_total / 10).clamp(64, 192)
        } else {
            (effective_total / 4).clamp(128, 512)
        };
        let burst_cap_mb = override_burst_cap_mb
            .map(|v| v.max(base_mb))
            .unwrap_or(default_burst)
            .max(base_mb);
        let reserve_mb = if is_android {
            (effective_total / 3).min((effective_total / 5).clamp(128, 384))
        } else {
            (effective_total / 3).min((effective_total / 8).clamp(128, 1024))
        };
        Self {
            is_android,
            base_mb,
            burst_cap_mb,
            reserve_mb,
            max_readahead_mb,
        }
    }

    pub(crate) fn readahead_for(&self, budget_mb: u64) -> u64 {
        (budget_mb / 4).clamp(4, self.max_readahead_mb)
    }

    pub(crate) fn recv_buf_kb(&self) -> Option<u64> {
        (!self.is_android && self.burst_cap_mb >= 128).then_some(4096)
    }

    pub(crate) fn send_buf_kb(&self) -> Option<u64> {
        (!self.is_android && self.burst_cap_mb >= 128).then_some(1024)
    }

    fn desired_mb(&self, system: Option<SystemMemMb>, current_cache_mb: u64) -> u64 {
        let Some(mem) = system else {
            return self.base_mb;
        };
        let headroom = mem
            .available_mb
            .saturating_add(current_cache_mb)
            .saturating_sub(self.reserve_mb);
        let quantized = (headroom / STEP_MB) * STEP_MB;
        quantized.clamp(self.base_mb, self.burst_cap_mb)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Sample {
    now: Instant,
    open_streams: usize,
    system: Option<SystemMemMb>,
    current_cache_mb: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct StepOutput {
    new_budget_mb: Option<u64>,
    trim: Option<TrimMode>,
}

struct RegulatorState {
    policy: RamPolicy,
    current_mb: u64,
    growth_streak: u8,
    idle_since: Option<Instant>,
    holdoff_until: Option<Instant>,
    settle_skip: bool,
}

impl RegulatorState {
    fn new(policy: RamPolicy) -> Self {
        Self {
            policy,
            current_mb: policy.base_mb,
            growth_streak: 0,
            idle_since: None,
            holdoff_until: None,
            settle_skip: false,
        }
    }

    fn on_trim(&mut self, now: Instant, level: i32) -> StepOutput {
        let hold_sec = if level >= TRIM_CRITICAL_LEVEL {
            HOLD_CRITICAL_SEC
        } else {
            HOLD_LOW_SEC
        };
        self.holdoff_until = Some(now + Duration::from_secs(hold_sec));
        self.growth_streak = 0;
        self.settle_skip = true;
        let changed = self.current_mb != self.policy.base_mb;
        self.current_mb = self.policy.base_mb;
        let trim = if level >= TRIM_CRITICAL_LEVEL {
            TrimMode::DropIdleAndEvict
        } else {
            TrimMode::EvictToLimit
        };
        StepOutput {
            new_budget_mb: changed.then_some(self.policy.base_mb),
            trim: Some(trim),
        }
    }

    fn step(&mut self, sample: Sample) -> StepOutput {
        if self.settle_skip {
            self.settle_skip = false;
            return StepOutput {
                new_budget_mb: None,
                trim: None,
            };
        }

        let desired = self
            .policy
            .desired_mb(sample.system, sample.current_cache_mb);
        let in_holdoff = self.holdoff_until.is_some_and(|until| sample.now < until);

        // Fast 1-tick shrink (endpoint deadband bypass when target hits base_mb).
        if desired < self.current_mb
            && (self.current_mb - desired >= STEP_MB || desired == self.policy.base_mb)
        {
            self.current_mb = desired;
            self.growth_streak = 0;
            self.settle_skip = true;
            return StepOutput {
                new_budget_mb: Some(desired),
                trim: Some(TrimMode::EvictToLimit),
            };
        }

        if sample.open_streams == 0 {
            self.growth_streak = 0;
            let since = *self.idle_since.get_or_insert(sample.now);
            if sample.now.saturating_duration_since(since) >= IDLE_GRACE
                && self.current_mb > self.policy.base_mb
            {
                self.current_mb = self.policy.base_mb;
                self.settle_skip = true;
                return StepOutput {
                    new_budget_mb: Some(self.policy.base_mb),
                    trim: Some(TrimMode::EvictToLimit),
                };
            }
            return StepOutput {
                new_budget_mb: None,
                trim: None,
            };
        }

        self.idle_since = None;
        if !in_holdoff && desired > self.current_mb && desired - self.current_mb >= STEP_MB {
            self.growth_streak = self.growth_streak.saturating_add(1);
            if self.growth_streak >= GROWTH_TICKS_REQUIRED {
                self.current_mb = desired;
                self.growth_streak = 0;
                return StepOutput {
                    new_budget_mb: Some(desired),
                    trim: None,
                };
            }
        } else {
            self.growth_streak = 0;
        }
        StepOutput {
            new_budget_mb: None,
            trim: None,
        }
    }
}

#[derive(Clone)]
pub(crate) struct RamRegulatorHandle {
    effective_budget_mb: Arc<AtomicU64>,
    wake: Arc<Notify>,
    #[cfg_attr(not(target_os = "android"), allow(dead_code))]
    trim_tx: mpsc::UnboundedSender<i32>,
    #[cfg_attr(not(target_os = "android"), allow(dead_code))]
    policy: RamPolicy,
}

impl RamRegulatorHandle {
    pub(crate) fn effective_budget_mb(&self) -> u64 {
        self.effective_budget_mb.load(Ordering::Acquire)
    }

    pub(crate) fn notify_stream_opened(&self) {
        self.wake.notify_one();
    }

    #[cfg_attr(not(target_os = "android"), allow(dead_code))]
    pub(crate) fn on_trim_memory(&self, level: i32) {
        self.effective_budget_mb
            .store(self.policy.base_mb, Ordering::Release);
        let _ = self.trim_tx.send(level);
    }
}

async fn apply_step(engine: &Engine, effective: &AtomicU64, policy: &RamPolicy, out: StepOutput) {
    if let Some(budget_mb) = out.new_budget_mb {
        effective.store(budget_mb, Ordering::Release);
        let patch = EngineLimitsPatch {
            mem_total_mb: Some(budget_mb),
            mem_per_torrent_mb: Some(budget_mb),
            readahead_mb: Some(policy.readahead_for(budget_mb)),
            ..Default::default()
        };
        let _ = engine.update_limits(&patch).await;
    }
    if let Some(mode) = out.trim {
        let _ = engine.trim_memory(mode).await;
    }
}

pub(crate) fn spawn_ram_regulator(
    engine: Engine,
    policy: RamPolicy,
    mut stop_rx: watch::Receiver<bool>,
) -> (RamRegulatorHandle, tokio::task::JoinHandle<()>) {
    let effective_budget_mb = Arc::new(AtomicU64::new(policy.base_mb));
    let wake = Arc::new(Notify::new());
    let (trim_tx, mut trim_rx) = mpsc::unbounded_channel::<i32>();

    let handle = RamRegulatorHandle {
        effective_budget_mb: effective_budget_mb.clone(),
        wake: wake.clone(),
        trim_tx,
        policy,
    };

    let task = tokio::spawn(async move {
        let mut state = RegulatorState::new(policy);
        let mut ticker = tokio::time::interval(REGULATOR_TICK);
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        // Consume immediate first tick so first check happens at +5 s or on wakeup.
        ticker.tick().await;
        loop {
            tokio::select! {
                _ = stop_rx.changed() => {
                    if *stop_rx.borrow() {
                        break;
                    }
                }
                maybe_level = trim_rx.recv() => {
                    let Some(level) = maybe_level else { break; };
                    let out = state.on_trim(Instant::now(), level);
                    apply_step(&engine, &effective_budget_mb, &policy, out).await;
                }
                () = wake.notified() => {
                    let cache_mb = u64::try_from(payload_bytes().max(0)).unwrap_or(0) / (1024 * 1024);
                    let out = state.step(Sample {
                        now: Instant::now(),
                        open_streams: engine.open_streams(),
                        system: read_system_memory_mb(),
                        current_cache_mb: cache_mb,
                    });
                    apply_step(&engine, &effective_budget_mb, &policy, out).await;
                }
                _ = ticker.tick() => {
                    let cache_mb = u64::try_from(payload_bytes().max(0)).unwrap_or(0) / (1024 * 1024);
                    let out = state.step(Sample {
                        now: Instant::now(),
                        open_streams: engine.open_streams(),
                        system: read_system_memory_mb(),
                        current_cache_mb: cache_mb,
                    });
                    apply_step(&engine, &effective_budget_mb, &policy, out).await;
                }
            }
        }
    });

    (handle, task)
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn policy_bounds_android_desktop_and_override() {
        let android = RamPolicy::compute(
            true,
            None,
            Some(SystemMemMb {
                total_mb: 1500,
                available_mb: 600,
            }),
        );
        assert_eq!(android.base_mb, 32);
        assert_eq!(android.burst_cap_mb, 150);
        assert_eq!(android.reserve_mb, 300);
        assert_eq!(android.recv_buf_kb(), None);

        let desktop = RamPolicy::compute(
            false,
            None,
            Some(SystemMemMb {
                total_mb: 4096,
                available_mb: 2048,
            }),
        );
        assert_eq!(desktop.base_mb, 64);
        assert_eq!(desktop.burst_cap_mb, 512);
        assert_eq!(desktop.reserve_mb, 512);
        assert_eq!(desktop.recv_buf_kb(), Some(4096));
        assert_eq!(desktop.send_buf_kb(), Some(1024));

        let overridden = RamPolicy::compute(false, Some(256), None);
        assert_eq!(overridden.burst_cap_mb, 256);
        assert_eq!(overridden.desired_mb(None, 0), 64);
    }

    fn desktop_policy() -> RamPolicy {
        RamPolicy::compute(
            false,
            None,
            Some(SystemMemMb {
                total_mb: 4096,
                available_mb: 2048,
            }),
        )
    }

    fn tick(at: Instant, open_streams: usize, available_mb: u64) -> Sample {
        Sample {
            now: at,
            open_streams,
            system: Some(SystemMemMb {
                total_mb: 4096,
                available_mb,
            }),
            current_cache_mb: 64,
        }
    }

    #[test]
    fn regulator_growth_gate_fast_shrink_and_idle_grace() {
        let mut st = RegulatorState::new(desktop_policy());
        let t0 = Instant::now();
        // Needs 2 consecutive ticks with open_streams > 0 to grow.
        assert_eq!(
            st.step(tick(t0, 1, 2048)),
            StepOutput {
                new_budget_mb: None,
                trim: None
            }
        );
        assert_eq!(
            st.step(tick(t0 + Duration::from_secs(5), 1, 2048)),
            StepOutput {
                new_budget_mb: Some(512),
                trim: None
            }
        );
        // Tight memory shrinks in 1 tick with EvictToLimit and sets 1-tick settle guard.
        assert_eq!(
            st.step(tick(t0 + Duration::from_secs(10), 1, 520)),
            StepOutput {
                new_budget_mb: Some(64),
                trim: Some(TrimMode::EvictToLimit)
            }
        );
        assert_eq!(
            st.step(tick(t0 + Duration::from_secs(15), 1, 2048)),
            StepOutput {
                new_budget_mb: None,
                trim: None
            }
        );
        // Grow again, then verify 45 s idle grace steps back down to base_mb.
        let _ = st.step(tick(t0 + Duration::from_secs(20), 1, 2048));
        assert_eq!(
            st.step(tick(t0 + Duration::from_secs(25), 1, 2048)),
            StepOutput {
                new_budget_mb: Some(512),
                trim: None
            }
        );
        assert_eq!(
            st.step(tick(t0 + Duration::from_secs(30), 0, 2048)),
            StepOutput {
                new_budget_mb: None,
                trim: None
            }
        );
        assert_eq!(
            st.step(tick(t0 + Duration::from_secs(75), 0, 2048)),
            StepOutput {
                new_budget_mb: Some(64),
                trim: Some(TrimMode::EvictToLimit)
            }
        );
    }

    #[test]
    fn regulator_critical_trim_enforces_180s_holdoff() {
        let mut st = RegulatorState::new(desktop_policy());
        let t0 = Instant::now();
        assert_eq!(
            st.on_trim(t0, 15),
            StepOutput {
                new_budget_mb: None,
                trim: Some(TrimMode::DropIdleAndEvict)
            }
        );
        let _ = st.step(tick(t0 + Duration::from_secs(5), 1, 2048));
        assert_eq!(
            st.step(tick(t0 + Duration::from_secs(80), 1, 2048)),
            StepOutput {
                new_budget_mb: None,
                trim: None
            }
        );
        assert_eq!(
            st.step(tick(t0 + Duration::from_secs(179), 1, 2048)),
            StepOutput {
                new_budget_mb: None,
                trim: None
            }
        );
        let _ = st.step(tick(t0 + Duration::from_secs(181), 1, 2048));
        assert_eq!(
            st.step(tick(t0 + Duration::from_secs(186), 1, 2048)),
            StepOutput {
                new_budget_mb: Some(512),
                trim: None
            }
        );
    }
}
