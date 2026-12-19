//! 自动降档策略与单次恢复流程。纯策略可用假时钟测试；恢复流程通过闭包注入真实操作。

use crate::monitor::{ram_pressure, vram_pressure, Pressure, ResSample};

pub const CACHE_FLOOR: u32 = 2600;
pub const COOLDOWN_MS: u64 = 120_000;
pub const NO_CHANGE_ALERT_MS: u64 = 120_000;
pub const CRIT_ALERT_MS: u64 = 60_000;
pub const UNKNOWN_ALERT_MS: u64 = 60_000;
pub const MAX_ATTEMPTS: u8 = 6;
pub const BASE_BACKOFF_MS: u64 = 120_000;
pub const MAX_BACKOFF_MS: u64 = 900_000;

/// 内存吃紧时上下文档位降级：高档位先切 128k，再切 64k（下限）。
pub fn degrade_context(old: &str) -> Option<&'static str> {
    match old.to_ascii_lowercase().as_str() {
        "128k" => Some("64k"),
        "64k" | "4k" => None,
        _ => Some("128k"),
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct GuardAction {
    pub new_context: Option<&'static str>,
    pub new_cache: Option<u32>,
    pub is_critical: bool,
    pub what: String,
}

#[derive(Clone, Debug, PartialEq)]
pub enum GuardAlert {
    NoChange(String),
    CriticalDuringCooldown(String),
    UnknownSample,
    UnknownRunState,
    AttemptsExhausted(String),
    Halted(String),
}

#[derive(Clone, Debug, PartialEq, Default)]
pub struct GuardDecision {
    pub action: Option<GuardAction>,
    pub alert: Option<GuardAlert>,
}

impl GuardDecision {
    fn alert(alert: GuardAlert) -> Self {
        Self { action: None, alert: Some(alert) }
    }
}

#[derive(Clone, Debug)]
pub struct GuardState {
    low_ram_streak: u8,
    low_vram_streak: u8,
    last_noop_alert_ms: Option<u64>,
    last_blocked_crit_ms: Option<u64>,
    last_unknown_alert_ms: Option<u64>,
    cooldown_until_ms: Option<u64>,
    pub start_attempts: u8,
    pub successes: u8,
    pub failures: u8,
    pub consecutive_failures: u8,
    pub loop_stopped: bool,
}

impl Default for GuardState {
    fn default() -> Self {
        Self {
            low_ram_streak: 0,
            low_vram_streak: 0,
            last_noop_alert_ms: None,
            last_blocked_crit_ms: None,
            last_unknown_alert_ms: None,
            cooldown_until_ms: None,
            start_attempts: 0,
            successes: 0,
            failures: 0,
            consecutive_failures: 0,
            loop_stopped: false,
        }
    }
}

impl GuardState {
    fn rate_ok(last: Option<u64>, now_ms: u64, interval: u64) -> bool {
        last.map_or(true, |t| now_ms.saturating_sub(t) >= interval)
    }

    fn reset_streaks(&mut self) {
        self.low_ram_streak = 0;
        self.low_vram_streak = 0;
    }

    pub fn reset_samples(&mut self) {
        self.reset_streaks();
    }

    /// 观察一次资源样本。未知样本、运行配置未知、无候选都不会消耗尝试额度。
    pub fn observe(
        &mut self,
        now_ms: u64,
        auto_vram: bool,
        r: &ResSample,
        run: Option<(&str, u32)>,
    ) -> GuardDecision {
        if self.loop_stopped {
            if Self::rate_ok(self.last_noop_alert_ms, now_ms, NO_CHANGE_ALERT_MS) {
                self.last_noop_alert_ms = Some(now_ms);
                return GuardDecision::alert(GuardAlert::Halted(
                    "自动降档已停止，需人工检查服务后重新启用".into(),
                ));
            }
            return GuardDecision::default();
        }

        let ram_known = r.ram_known();
        let vram_known = r.vram_known();
        if !ram_known || (auto_vram && !vram_known) {
            self.reset_streaks();
            if Self::rate_ok(self.last_unknown_alert_ms, now_ms, UNKNOWN_ALERT_MS) {
                self.last_unknown_alert_ms = Some(now_ms);
                return GuardDecision::alert(GuardAlert::UnknownSample);
            }
            return GuardDecision::default();
        }

        let Some((old_ctx, cur_cache)) = run else {
            self.reset_streaks();
            if Self::rate_ok(self.last_unknown_alert_ms, now_ms, UNKNOWN_ALERT_MS) {
                self.last_unknown_alert_ms = Some(now_ms);
                return GuardDecision::alert(GuardAlert::UnknownRunState);
            }
            return GuardDecision::default();
        };

        let ram_p = ram_pressure(r);
        let vram_p = if auto_vram { vram_pressure(r) } else { Pressure::Ok };
        if ram_p != Pressure::Ok {
            self.low_ram_streak = self.low_ram_streak.saturating_add(1);
        } else {
            self.low_ram_streak = 0;
        }
        if vram_p != Pressure::Ok {
            self.low_vram_streak = self.low_vram_streak.saturating_add(1);
        } else {
            self.low_vram_streak = 0;
        }
        let ram_need = if ram_p == Pressure::Critical { 1 } else { 2 };
        let vram_need = if vram_p == Pressure::Critical { 1 } else { 2 };
        let ram_hit = ram_p != Pressure::Ok && self.low_ram_streak >= ram_need;
        let vram_hit = vram_p != Pressure::Ok && self.low_vram_streak >= vram_need;
        if !ram_hit && !vram_hit {
            return GuardDecision::default();
        }

        // 先算候选，再决定是否消耗冷却/尝试额度。
        let new_context = if ram_hit { degrade_context(old_ctx) } else { None };
        let new_cache = if vram_hit && cur_cache > CACHE_FLOOR {
            Some(cur_cache.saturating_sub(384).max(CACHE_FLOOR))
        } else {
            None
        };
        let critical = ram_p == Pressure::Critical || vram_p == Pressure::Critical;

        if new_context.is_none() && new_cache.is_none() {
            if Self::rate_ok(self.last_noop_alert_ms, now_ms, NO_CHANGE_ALERT_MS) {
                self.last_noop_alert_ms = Some(now_ms);
                let msg = format!(
                    "内存/显存吃紧，但上下文已是 {}、专家缓存 {} 已到下限，无档可降；建议关闭其他程序或停止服务",
                    old_ctx, cur_cache
                );
                return GuardDecision::alert(GuardAlert::NoChange(msg));
            }
            return GuardDecision::default();
        }

        if let Some(until) = self.cooldown_until_ms {
            if now_ms < until {
                if critical
                    && Self::rate_ok(self.last_blocked_crit_ms, now_ms, CRIT_ALERT_MS)
                {
                    self.last_blocked_crit_ms = Some(now_ms);
                    let msg = format!(
                        "资源仍处于危急状态（内存可用 {} MiB，提交可用 {} MiB，显存剩余 {} MiB）；冷却中，暂不重启",
                        r.ram_avail_mb,
                        r.commit_avail_mb,
                        r.vram_free_mb()
                    );
                    return GuardDecision::alert(GuardAlert::CriticalDuringCooldown(msg));
                }
                return GuardDecision::default();
            }
        }

        if self.start_attempts >= MAX_ATTEMPTS {
            if Self::rate_ok(self.last_noop_alert_ms, now_ms, NO_CHANGE_ALERT_MS) {
                self.last_noop_alert_ms = Some(now_ms);
                return GuardDecision::alert(GuardAlert::AttemptsExhausted(format!(
                    "自动降档已尝试 {} 次，停止自动重启，请人工检查",
                    self.start_attempts
                )));
            }
            return GuardDecision::default();
        }

        let mut parts: Vec<String> = Vec::new();
        if let Some(c) = new_context {
            parts.push(format!("上下文 {old_ctx} → {c}"));
        }
        if let Some(c) = new_cache {
            parts.push(format!("专家缓存 {cur_cache} → {c}"));
        }
        self.start_attempts = self.start_attempts.saturating_add(1);
        self.reset_streaks();
        GuardDecision {
            action: Some(GuardAction {
                new_context,
                new_cache,
                is_critical: critical,
                what: parts.join("，"),
            }),
            alert: None,
        }
    }

    pub fn record_success(&mut self, now_ms: u64) {
        self.successes = self.successes.saturating_add(1);
        self.consecutive_failures = 0;
        self.cooldown_until_ms = Some(now_ms.saturating_add(COOLDOWN_MS));
        self.reset_streaks();
    }

    pub fn record_failure(&mut self, now_ms: u64) {
        self.failures = self.failures.saturating_add(1);
        self.consecutive_failures = self.consecutive_failures.saturating_add(1);
        let shift = (self.consecutive_failures.saturating_sub(1)).min(5) as u32;
        let backoff = BASE_BACKOFF_MS
            .saturating_mul(1u64 << shift)
            .min(MAX_BACKOFF_MS);
        self.cooldown_until_ms = Some(now_ms.saturating_add(backoff));
        self.reset_streaks();
    }

    pub fn halt(&mut self) {
        self.loop_stopped = true;
        self.reset_streaks();
    }

    pub fn cooldown_until(&self) -> Option<u64> {
        self.cooldown_until_ms
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RecoveryOutcome {
    /// 前置检查没通过（端口上是别的程序、入口代码不一致等）：什么都没动
    PreflightRefused(String),
    CancelledBeforeStop,
    InFlightTimeout,
    SaveFailed,
    StopFailed,
    CancelledStopped,
    Success,
    StartFailedRollbackSkipped,
    StartFailedRolledBack,
    StartFailedRollbackFailed,
}

impl RecoveryOutcome {
    pub fn success(self) -> bool {
        matches!(self, RecoveryOutcome::Success)
    }

    pub fn rolled_back(self) -> bool {
        matches!(self, RecoveryOutcome::StartFailedRolledBack)
    }
}

pub struct RecoveryIo<C> {
    pub wait_inflight: Box<dyn FnMut() -> bool>,
    pub cancelled: Box<dyn Fn() -> bool>,
    pub save: Box<dyn FnMut(&C) -> bool>,
    pub stop: Box<dyn FnMut() -> bool>,
    pub start: Box<dyn FnMut(&C) -> bool>,
    pub verify_generation: Box<dyn FnMut(&C) -> bool>,
    pub resources_allow_rollback: Box<dyn FnMut() -> bool>,
}

/// 一次自动降档重启：等待在途请求 → 原子保存候选 → 确认旧进程退出 → 启动并短生成验证。
/// 失败最多回滚一次；手动取消或资源不足时不再启动旧配置。
pub fn execute_recovery<C>(old: &C, new: &C, io: &mut RecoveryIo<C>) -> RecoveryOutcome {
    if (io.cancelled)() {
        return RecoveryOutcome::CancelledBeforeStop;
    }
    if !(io.wait_inflight)() {
        return RecoveryOutcome::InFlightTimeout;
    }
    if (io.cancelled)() {
        return RecoveryOutcome::CancelledBeforeStop;
    }
    if !(io.save)(new) {
        return RecoveryOutcome::SaveFailed;
    }
    if (io.cancelled)() {
        (io.save)(old);
        return RecoveryOutcome::CancelledBeforeStop;
    }
    if !(io.stop)() {
        (io.save)(old);
        return RecoveryOutcome::StopFailed;
    }
    if (io.cancelled)() {
        (io.save)(old);
        (io.stop)();
        return RecoveryOutcome::CancelledStopped;
    }
    let started = (io.start)(new);
    let verified = started && (io.verify_generation)(new);
    if started && verified && !(io.cancelled)() {
        return RecoveryOutcome::Success;
    }
    if (io.cancelled)() {
        (io.save)(old);
        (io.stop)();
        return RecoveryOutcome::CancelledStopped;
    }
    let allow_rollback = (io.resources_allow_rollback)();
    let restored_config = (io.save)(old);
    let stopped_new = (io.stop)();
    if !restored_config || !stopped_new {
        return RecoveryOutcome::StartFailedRollbackFailed;
    }
    if !allow_rollback {
        return RecoveryOutcome::StartFailedRollbackSkipped;
    }
    let rollback_ok = (io.start)(old) && (io.verify_generation)(old);
    if rollback_ok {
        RecoveryOutcome::StartFailedRolledBack
    } else {
        RecoveryOutcome::StartFailedRollbackFailed
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::monitor::ResSample;

    fn sample(ram_avail: u32, load: u32, commit_avail: u32, vram_used: u32) -> ResSample {
        ResSample {
            ram_total_mb: 32768,
            ram_avail_mb: ram_avail,
            mem_load: load,
            commit_total_mb: 52000,
            commit_avail_mb: commit_avail,
            vram_total_mb: 12288,
            vram_used_mb: vram_used,
        }
    }

    #[test]
    fn six_vram_floor_alerts_do_not_consume_quota() {
        let mut g = GuardState::default();
        let floor = sample(4096, 60, 8192, 12100); // VRAM free 188 => Critical, cache at floor
        let mut actions = 0;
        let mut alerts = 0;
        for i in 0..6u64 {
            let d = g.observe(i * 121_000, true, &floor, Some(("300k", CACHE_FLOOR)));
            if d.action.is_some() {
                actions += 1;
            }
            if matches!(d.alert, Some(GuardAlert::NoChange(_))) {
                alerts += 1;
            }
        }
        assert_eq!(actions, 0);
        assert_eq!(alerts, 6);
        assert_eq!(g.start_attempts, 0);
        assert_eq!(g.successes, 0);

        let ram_crit = sample(400, 60, 8192, 11000);
        let d = g.observe(6 * 121_000, true, &ram_crit, Some(("300k", CACHE_FLOOR)));
        assert!(d.action.is_some(), "later RAM downgrade must still run");
        assert_eq!(g.start_attempts, 1);
    }

    #[test]
    fn cooldown_boundary_and_critical_alert() {
        let mut g = GuardState::default();
        let crit = sample(400, 60, 8192, 11000);
        let d = g.observe(0, true, &crit, Some(("300k", 3600)));
        assert_eq!(d.action.as_ref().unwrap().new_context, Some("128k"));
        g.record_success(0);

        let d = g.observe(10_000, true, &crit, Some(("128k", 3600)));
        assert!(d.action.is_none());
        assert!(matches!(d.alert, Some(GuardAlert::CriticalDuringCooldown(_))));

        let d = g.observe(119_000, true, &crit, Some(("128k", 3600)));
        assert!(d.action.is_none());
        let d = g.observe(120_000, true, &crit, Some(("128k", 3600)));
        assert_eq!(d.action.as_ref().unwrap().new_context, Some("64k"));
        assert_eq!(g.start_attempts, 2);
    }

    #[test]
    fn thresholds_and_short_peak() {
        let mut g = GuardState::default();
        // RAM 1023 => Warn；峰值一次不触发，连续两次才触发
        let warn = sample(1023, 60, 8192, 11000);
        assert!(g.observe(0, true, &warn, Some(("300k", 3600))).action.is_none());
        assert!(g.observe(2_000, true, &warn, Some(("300k", 3600))).action.is_some());
        g.record_success(2_000);

        // 1024 且负载 91% => Ok；显存 512 => Ok
        let ok = sample(1024, 91, 8192, 11776);
        let mut g = GuardState::default();
        assert!(g.observe(0, true, &ok, Some(("300k", 3600))).action.is_none());
        let vram_warn = sample(4096, 60, 8192, 11900); // free 388 Warn
        assert!(g.observe(2_000, true, &vram_warn, Some(("300k", 3600))).action.is_none());
        let d = g.observe(4_000, true, &vram_warn, Some(("300k", 3600)));
        assert_eq!(d.action.as_ref().unwrap().new_cache, Some(3216));
    }

    #[test]
    fn unknown_samples_and_disabled_vram() {
        let mut g = GuardState::default();
        let unknown = ResSample::default();
        assert!(matches!(
            g.observe(0, true, &unknown, Some(("300k", 3600))).alert,
            Some(GuardAlert::UnknownSample)
        ));
        assert_eq!(g.low_ram_streak, 0);

        // 自动显存开关关闭时，显存未知不阻止内存降档
        let mut vram_unknown = sample(400, 60, 8192, 0);
        vram_unknown.vram_total_mb = 0;
        let d = g.observe(2_000, false, &vram_unknown, Some(("300k", 3600)));
        assert_eq!(d.action.as_ref().unwrap().new_context, Some("128k"));

        // 运行配置读不到 => 报告未知，不触发
        let mut g = GuardState::default();
        let crit = sample(400, 60, 8192, 11000);
        let d = g.observe(0, true, &crit, None);
        assert!(d.action.is_none());
        assert!(matches!(d.alert, Some(GuardAlert::UnknownRunState)));
    }

    #[test]
    fn failure_backoff_and_attempt_cap() {
        let mut g = GuardState::default();
        let crit = sample(400, 60, 8192, 11000);
        let mut now = 0u64;
        for attempt in 0..MAX_ATTEMPTS {
            let d = g.observe(now, true, &crit, Some(("300k", 3600)));
            assert!(d.action.is_some(), "attempt {attempt}");
            g.record_failure(now);
            let expected = BASE_BACKOFF_MS.saturating_mul(1u64 << attempt.min(5)).min(MAX_BACKOFF_MS);
            assert_eq!(g.cooldown_until(), Some(now + expected));
            // 退避内阻止
            let blocked = g.observe(now + expected - 1, true, &crit, Some(("300k", 3600)));
            assert!(blocked.action.is_none());
            now += expected;
        }
        assert_eq!(g.start_attempts, MAX_ATTEMPTS);
        let d = g.observe(now, true, &crit, Some(("300k", 3600)));
        assert!(d.action.is_none(), "now={now} d={d:?} g={g:?}");
        assert!(matches!(d.alert, Some(GuardAlert::AttemptsExhausted(_))), "now={now} d={d:?} g={g:?}");
    }

    #[derive(Clone)]
    struct FakeCfg(&'static str);

    fn base_io(
        log: std::rc::Rc<std::cell::RefCell<Vec<String>>>,
        save_ok: bool,
        stop_ok: bool,
        start_ok: bool,
        verify_ok: bool,
        rollback_ok: bool,
        cancel_after: usize,
    ) -> RecoveryIo<FakeCfg> {
        let calls = std::rc::Rc::new(std::cell::Cell::new(0usize));
        let tick = {
            let calls = calls.clone();
            move || {
                let n = calls.get() + 1;
                calls.set(n);
                n > cancel_after
            }
        };
        let l1 = log.clone();
        let l2 = log.clone();
        let l3 = log.clone();
        let l4 = log.clone();
        let l5 = log.clone();
        let l6 = log.clone();
        RecoveryIo {
            wait_inflight: Box::new(move || {
                l1.borrow_mut().push("wait".into());
                true
            }),
            cancelled: Box::new(tick),
            save: Box::new(move |c: &FakeCfg| {
                l2.borrow_mut().push(format!("save:{}", c.0));
                save_ok
            }),
            stop: Box::new(move || {
                l3.borrow_mut().push("stop".into());
                stop_ok
            }),
            start: Box::new(move |c: &FakeCfg| {
                l4.borrow_mut().push(format!("start:{}", c.0));
                start_ok
            }),
            verify_generation: Box::new(move |c: &FakeCfg| {
                l5.borrow_mut().push(format!("verify:{}", c.0));
                if c.0 == "new" { verify_ok } else { true }
            }),
            resources_allow_rollback: Box::new(move || {
                l6.borrow_mut().push("rollback_allowed".into());
                rollback_ok
            }),
        }
    }

    #[test]
    fn save_failure_does_not_stop_old_service() {
        let log = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
        let mut io = base_io(log.clone(), false, true, true, true, true, usize::MAX);
        let out = execute_recovery(&FakeCfg("old"), &FakeCfg("new"), &mut io);
        assert_eq!(out, RecoveryOutcome::SaveFailed);
        assert_eq!(*log.borrow(), vec!["wait", "save:new"]);
    }

    #[test]
    fn stop_failure_never_starts_second_process() {
        let log = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
        let mut io = base_io(log.clone(), true, false, true, true, true, usize::MAX);
        let out = execute_recovery(&FakeCfg("old"), &FakeCfg("new"), &mut io);
        assert_eq!(out, RecoveryOutcome::StopFailed);
        let events = log.borrow().clone();
        assert!(events.contains(&"stop".to_string()));
        assert!(!events.iter().any(|e| e.starts_with("start:new")));
        assert!(events.contains(&"save:old".to_string()));
    }

    #[test]
    fn lazy_http_up_but_generation_failure_rolls_back_once() {
        let log = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
        let mut io = base_io(log.clone(), true, true, true, false, true, usize::MAX);
        let out = execute_recovery(&FakeCfg("old"), &FakeCfg("new"), &mut io);
        assert_eq!(out, RecoveryOutcome::StartFailedRolledBack);
        let events = log.borrow().clone();
        assert_eq!(
            events,
            vec![
                "wait",
                "save:new",
                "stop",
                "start:new",
                "verify:new",
                "rollback_allowed",
                "save:old",
                "stop",
                "start:old",
                "verify:old"
            ]
        );
    }

    #[test]
    fn rollback_skipped_when_resources_disallow() {
        let log = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
        let mut io = base_io(log.clone(), true, true, false, false, false, usize::MAX);
        let out = execute_recovery(&FakeCfg("old"), &FakeCfg("new"), &mut io);
        assert_eq!(out, RecoveryOutcome::StartFailedRollbackSkipped);
        let events = log.borrow().clone();
        assert!(events.contains(&"save:old".to_string()));
        assert!(!events.iter().any(|e| e == "start:old"));
    }

    #[test]
    fn rollback_config_write_failure_never_starts_old_process() {
        let log = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
        let l = log.clone();
        let mut io = base_io(log.clone(), true, true, true, false, true, usize::MAX);
        io.save = Box::new(move |c: &FakeCfg| {
            l.borrow_mut().push(format!("save:{}", c.0));
            c.0 == "new"
        });
        let out = execute_recovery(&FakeCfg("old"), &FakeCfg("new"), &mut io);
        assert_eq!(out, RecoveryOutcome::StartFailedRollbackFailed);
        assert_eq!(*log.borrow(), vec!["wait", "save:new", "stop", "start:new", "verify:new",
            "rollback_allowed", "save:old", "stop"]);
    }

    #[test]
    fn rollback_stop_failure_never_starts_a_duplicate() {
        let log = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
        let l = log.clone();
        let mut first = true;
        let mut io = base_io(log.clone(), true, true, true, false, true, usize::MAX);
        io.stop = Box::new(move || {
            l.borrow_mut().push("stop".into());
            std::mem::replace(&mut first, false)
        });
        let out = execute_recovery(&FakeCfg("old"), &FakeCfg("new"), &mut io);
        assert_eq!(out, RecoveryOutcome::StartFailedRollbackFailed);
        assert_eq!(*log.borrow(), vec!["wait", "save:new", "stop", "start:new", "verify:new",
            "rollback_allowed", "save:old", "stop"]);
    }

    #[test]
    fn inflight_timeout_touches_nothing() {
        let log = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
        let l = log.clone();
        let mut io = base_io(log.clone(), true, true, true, true, true, usize::MAX);
        io.wait_inflight = Box::new(move || {
            l.borrow_mut().push("wait".into());
            false
        });
        let out = execute_recovery(&FakeCfg("old"), &FakeCfg("new"), &mut io);
        assert_eq!(out, RecoveryOutcome::InFlightTimeout);
        assert_eq!(*log.borrow(), vec!["wait"]);
    }

    #[test]
    fn manual_cancel_after_stop_leaves_service_stopped() {
        // wait=1, cancelled checks: check1, check2, check3 after save, check4 after stop
        let log = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
        let mut io = base_io(log.clone(), true, true, true, true, true, 3);
        let out = execute_recovery(&FakeCfg("old"), &FakeCfg("new"), &mut io);
        assert_eq!(out, RecoveryOutcome::CancelledStopped);
        let events = log.borrow().clone();
        assert!(events.contains(&"save:old".to_string()));
        assert!(!events.iter().any(|e| e.starts_with("start:")));
    }
}
