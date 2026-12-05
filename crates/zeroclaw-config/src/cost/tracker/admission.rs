//! Admission and JSONL settlement share the storage lock. Reservations exist
//! only in this process and are never written as spend.
use super::{BudgetScope, CostStorage, CostTracker, ReportingPeriod, SubtreeSpend};
use crate::cost::BudgetPeriod;
use chrono::{DateTime, Datelike, Utc};
use std::collections::HashMap;
use std::sync::{Arc, Weak};
use uuid::Uuid;
pub use zeroclaw_api::agent::BudgetRisk;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BudgetAdmission {
    pub risk: Option<BudgetRisk>,
    pub pause: bool,
}

impl BudgetAdmission {
    const ALLOW: Self = Self {
        risk: None,
        pause: false,
    };

    fn strongest(self, other: Self) -> Self {
        if (other.pause, other.risk) > (self.pause, self.risk) {
            other
        } else {
            self
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Policy {
    Warn,
    Block,
    PauseOnRisk,
}

impl Policy {
    fn from_mode(mode: &str) -> Self {
        match mode {
            "pause_on_risk" => Self::PauseOnRisk,
            "block" => Self::Block,
            // route_down has no implemented model substitution.
            _ => Self::Warn,
        }
    }

    fn unavailable(self, error: &anyhow::Error) -> BudgetAdmission {
        ::zeroclaw_log::record!(
            WARN,
            ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Fail)
                .with_attrs(serde_json::json!({"error": error.to_string()})),
            "provider_budget_balance_unavailable"
        );
        BudgetAdmission {
            risk: Some(BudgetRisk::Unavailable),
            pause: self == Self::PauseOnRisk,
        }
    }
}

struct PendingSend {
    started: DateTime<Utc>,
    maximum: Option<f64>,
    alias: Option<String>,
    inherited: Vec<Weak<SubtreeSpend>>,
}

#[derive(Default)]
pub(super) struct PendingSends {
    by_id: HashMap<String, PendingSend>,
    // A failed append, unaccounted operation, or possibly eager opaque
    // stream dropped before its first poll has no matching durable receipt.
    last_unmatched: Option<DateTime<Utc>>,
}

#[derive(Default, Clone, Copy)]
struct Exposure {
    bounded_usd: f64,
    unbounded: bool,
}

impl PendingSends {
    pub(super) fn recorded(&mut self, id: &str) {
        self.by_id.remove(id);
    }

    fn outstanding(
        &self,
        period: BudgetPeriod,
        now: DateTime<Utc>,
        scope: Option<&Arc<SubtreeSpend>>,
    ) -> Exposure {
        let mut result = Exposure {
            unbounded: self.last_unmatched.is_some_and(|at| match period {
                BudgetPeriod::Day => at.date_naive() == now.date_naive(),
                BudgetPeriod::Month => at.year() == now.year() && at.month() == now.month(),
            }),
            ..Exposure::default()
        };
        // Charge timing around UTC midnight is uncertain until a row settles.
        // Count live calls even when the clock has rolled into a new period.
        for hold in self.by_id.values().filter(|hold| {
            scope.is_none_or(|scope| {
                hold.alias.as_deref() == Some(scope.alias.as_str())
                    || hold
                        .inherited
                        .iter()
                        .any(|parent| Weak::ptr_eq(parent, &Arc::downgrade(scope)))
            })
        }) {
            match hold.maximum {
                Some(maximum) => result.bounded_usd += maximum,
                None => result.unbounded = true,
            }
        }
        result
    }
}

#[derive(Clone, Copy)]
struct AdmissionPolicy {
    mode: Policy,
    threshold: u8,
    daily: f64,
    monthly: f64,
}

impl AdmissionPolicy {
    fn evaluate(
        self,
        spent: f64,
        limit: f64,
        complete: bool,
        pending: Exposure,
        candidate: Option<f64>,
    ) -> BudgetAdmission {
        let strict = self.mode == Policy::PauseOnRisk;
        let block = self.mode != Policy::Warn;
        let projected = spent + pending.bounded_usd + candidate.unwrap_or_default();
        let (risk, pause) = if spent > limit || (block && spent == limit && candidate != Some(0.0))
        {
            (BudgetRisk::Depleted, true)
        } else if !projected.is_finite() || projected > limit {
            (BudgetRisk::ProjectedLimit, block)
        } else if strict && (!complete || pending.unbounded) {
            (BudgetRisk::UncertainBalance, true)
        } else if strict && candidate.is_none() {
            (BudgetRisk::UnknownRequestCost, true)
        } else if projected >= limit * f64::from(self.threshold.min(100)) / 100.0 {
            (BudgetRisk::WarningThreshold, false)
        } else if !complete || pending.unbounded {
            (BudgetRisk::UncertainBalance, false)
        } else if candidate.is_none() {
            (BudgetRisk::UnknownRequestCost, false)
        } else {
            return BudgetAdmission::ALLOW;
        };
        BudgetAdmission {
            risk: Some(risk),
            pause,
        }
    }
}

impl CostTracker {
    /// Transport selection hint. Admission re-reads the live contract after
    /// the transport is built so a cap added on reload cannot be used on a
    /// client that still follows redirects or performs automatic retries.
    pub fn has_provider_send_maximum(&self, provider: &str, model: &str) -> bool {
        self.is_enabled()
            && self
                .config
                .read()
                .enforcement
                .request_maximum(provider, model)
                .is_some()
    }

    /// A cap is an operator-attested, externally enforced all-in price for one
    /// POST through the exact configured serving profile. A retry is a new send.
    pub fn admit_provider_send(
        &self,
        id: Option<Uuid>,
        provider_ref: &str,
        model: &str,
        single_send: bool,
        agent_alias: Option<&str>,
    ) -> BudgetAdmission {
        if !self.is_enabled() {
            return BudgetAdmission::ALLOW;
        }
        let (policy, maximum) = {
            let config = self.config.read();
            let maximum = single_send
                .then(|| config.enforcement.request_maximum(provider_ref, model))
                .flatten();
            (
                AdmissionPolicy {
                    mode: Policy::from_mode(&config.enforcement.mode),
                    threshold: config.warn_at_percent,
                    daily: config.daily_limit_usd,
                    monthly: config.monthly_limit_usd,
                },
                maximum,
            )
        };
        let mut storage = self.lock_storage();
        let now = Utc::now();
        let id = id.map(|id| id.to_string());
        let matched = id
            .as_ref()
            .is_some_and(|key| !storage.pending_sends.by_id.contains_key(key));
        let candidate = maximum.filter(|_| matched);
        let decision = self.evaluate_send(&mut storage, now, policy, candidate);
        if !decision.pause {
            if let Some(id) = id.filter(|_| matched) {
                let inherited = match &self.budget_scope {
                    BudgetScope::Agent { inherited, .. } => {
                        inherited.iter().map(Arc::downgrade).collect()
                    }
                    _ => Vec::new(),
                };
                storage.pending_sends.by_id.insert(
                    id,
                    PendingSend {
                        started: now,
                        maximum,
                        alias: agent_alias.map(str::to_owned),
                        inherited,
                    },
                );
            } else {
                storage.pending_sends.last_unmatched = Some(now);
            }
        }
        decision
    }

    /// Collapse an unmatchable receipt into one uncertain marker. This
    /// bounds memory across repeated write failures without inventing spend.
    pub fn abandon_unsettled_send(&self, id: Uuid) {
        let mut storage = self.lock_storage();
        if let Some(hold) = storage.pending_sends.by_id.remove(&id.to_string()) {
            let at = storage
                .pending_sends
                .last_unmatched
                .map_or(hold.started, |prior| prior.max(hold.started));
            storage.pending_sends.last_unmatched = Some(at);
        }
    }

    fn evaluate_send(
        &self,
        storage: &mut CostStorage,
        now: DateTime<Utc>,
        policy: AdmissionPolicy,
        candidate: Option<f64>,
    ) -> BudgetAdmission {
        let day = now.date_naive();
        let reporting_period = ReportingPeriod {
            day,
            year: day.year(),
            month: day.month(),
        };
        // With an ordinary unbounded candidate the user already receives an
        // uncertainty warning. Reuse the existing UTC aggregates until a
        // checkpoint or a bounded decision needs a factual balance breakdown.
        let raw = if policy.mode != Policy::PauseOnRisk
            && candidate.is_none()
            && matches!(storage.has_checkpoints(), Ok(false))
        {
            // An unavailable aggregate falls back to evaluating each period.
            storage
                .get_aggregated_costs_at_period(reporting_period)
                .ok()
        } else {
            None
        };
        let mut decision = BudgetAdmission::ALLOW;
        for (period, limit) in [
            (BudgetPeriod::Day, policy.daily),
            (BudgetPeriod::Month, policy.monthly),
        ] {
            let (spent, complete) = if let Some((daily, monthly)) = raw {
                (
                    if period == BudgetPeriod::Day {
                        daily
                    } else {
                        monthly
                    },
                    true,
                )
            } else {
                match storage.budget_balance_at(period, now, limit) {
                    Ok(balance) => (
                        balance.effective_spend_usd,
                        balance.coverage_complete
                            && balance.pricing_complete
                            && balance.estimated_requests == 0,
                    ),
                    Err(error) => {
                        decision = decision.strongest(policy.mode.unavailable(&error));
                        // Recorded spend is unknown; the nonnegative lower
                        // bound still lets pending or proposed charges bind.
                        (0.0, false)
                    }
                }
            };
            let effective_limit = match (&self.budget_scope, period) {
                (BudgetScope::SharedCapped { daily_ceiling_usd }, BudgetPeriod::Day) => {
                    limit.min(*daily_ceiling_usd)
                }
                _ => limit,
            };
            let pending = storage.pending_sends.outstanding(period, now, None);
            decision = decision.strongest(policy.evaluate(
                spent,
                effective_limit,
                complete,
                pending,
                candidate,
            ));
        }
        if let BudgetScope::Agent { own, inherited } = &self.budget_scope {
            let totals = storage.ensure_period_cache_current_at(reporting_period);
            if let Err(error) = &totals {
                decision = decision.strongest(policy.mode.unavailable(error));
            }
            for scope in std::iter::once(own).chain(inherited.iter()) {
                let own_spend = if totals.is_ok() {
                    storage.get_daily_cost_for_agent(&scope.alias)
                } else {
                    0.0
                };
                let spent = own_spend + scope.descendants_usd_for(day);
                let pending =
                    storage
                        .pending_sends
                        .outstanding(BudgetPeriod::Day, now, Some(scope));
                decision = decision.strongest(policy.evaluate(
                    spent,
                    scope.daily_ceiling_usd,
                    totals.is_ok(),
                    pending,
                    candidate,
                ));
            }
        }
        decision
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cost::{BudgetCheck, ReconcileRequest, TokenUsage};
    use crate::schema::CostConfig;
    use tempfile::TempDir;

    const PROFILE: &str = "custom.fixture";
    const MODEL: &str = "served";

    fn configuration(mode: &str) -> CostConfig {
        let mut config = CostConfig {
            daily_limit_usd: 1.0,
            monthly_limit_usd: 1.0,
            ..Default::default()
        };
        config.enforcement.mode = mode.to_string();
        config
            .enforcement
            .request_max_usd
            .insert(format!("{PROFILE}/{MODEL}"), 0.25);
        config
    }
    fn admit(tracker: &CostTracker) -> BudgetAdmission {
        tracker.admit_provider_send(Some(Uuid::new_v4()), PROFILE, MODEL, true, None)
    }

    #[test]
    fn correction_reopens_and_later_revision_closes_the_real_gate() {
        let directory = TempDir::new().unwrap();
        let tracker = CostTracker::new(configuration("pause_on_risk"), directory.path()).unwrap();
        tracker
            .record_usage(TokenUsage::new(MODEL, 1_000_000, 0, 0, 1.20, 0.0, 0.0))
            .unwrap();
        assert!(matches!(
            tracker.check_budget(0.0).unwrap(),
            BudgetCheck::Exceeded { .. }
        ));
        assert!(admit(&tracker).pause);
        let now = Utc::now();
        let mut req = ReconcileRequest {
            account: "fixture".into(),
            period: BudgetPeriod::Day,
            period_start: now.date_naive(),
            through: now,
            reported: "0.55".parse().unwrap(),
            whole_ledger: true,
            replace: None,
        };
        let day = tracker.reconcile(&req).unwrap();
        assert!(admit(&tracker).pause, "the month has its own coverage");
        req.period = BudgetPeriod::Month;
        req.period_start = now.date_naive().with_day(1).unwrap();
        tracker.reconcile(&req).unwrap();
        assert!(!matches!(
            tracker.check_budget(0.0).unwrap(),
            BudgetCheck::Exceeded { .. }
        ));
        assert_eq!(
            admit(&tracker),
            BudgetAdmission {
                risk: Some(BudgetRisk::WarningThreshold),
                pause: false
            }
        );
        let balance = tracker.budget_balance(BudgetPeriod::Day).unwrap();
        assert!((balance.effective_spend_usd - 0.55).abs() < f64::EPSILON);
        req.period = BudgetPeriod::Day;
        req.period_start = now.date_naive();
        req.replace = Some(day.revision.id);
        req.reported = "1.10".parse().unwrap();
        tracker.reconcile(&req).unwrap();
        assert_eq!(
            admit(&tracker),
            BudgetAdmission {
                risk: Some(BudgetRisk::Depleted),
                pause: true
            }
        );
    }

    #[test]
    fn threshold_and_mode_preserve_existing_over_limit_stop() {
        let directory = TempDir::new().unwrap();
        let mut config = configuration("warn");
        let tracker = CostTracker::new(config.clone(), directory.path()).unwrap();
        tracker
            .record_usage(TokenUsage::new(MODEL, 1_000_000, 0, 0, 0.85, 0.0, 0.0))
            .unwrap();
        assert_eq!(
            admit(&tracker),
            BudgetAdmission {
                risk: Some(BudgetRisk::ProjectedLimit),
                pause: false
            }
        );
        config.enforcement.mode = "block".into();
        tracker.update_config(config.clone());
        assert!(admit(&tracker).pause);
        config.enforcement.mode = "warn".into();
        tracker.update_config(config);
        tracker
            .record_usage(TokenUsage::new(MODEL, 1_000_000, 0, 0, 0.30, 0.0, 0.0))
            .unwrap();
        assert!(admit(&tracker).pause);
    }

    #[test]
    fn ordinary_unknown_month_cannot_hide_a_known_daily_warning() {
        let directory = TempDir::new().unwrap();
        let mut config = configuration("warn");
        config.monthly_limit_usd = 10.0;
        config.enforcement.request_max_usd.clear();
        let tracker = CostTracker::new(config, directory.path()).unwrap();
        tracker
            .record_usage(TokenUsage::new(MODEL, 1_000_000, 0, 0, 0.81, 0.0, 0.0))
            .unwrap();
        assert_eq!(
            admit(&tracker),
            BudgetAdmission {
                risk: Some(BudgetRisk::WarningThreshold),
                pause: false
            }
        );
    }

    #[test]
    fn strict_startup_failure_cannot_fall_back_to_an_unscoped_send() {
        let directory = TempDir::new().unwrap();
        let state_path = directory.path().join("state");
        std::fs::write(&state_path, b"blocked fixture directory").unwrap();
        let tracker =
            CostTracker::get_or_init_global(configuration("pause_on_risk"), directory.path())
                .unwrap();
        assert!(tracker.budget_balance(BudgetPeriod::Day).is_err());
        assert_eq!(
            admit(&tracker),
            BudgetAdmission {
                risk: Some(BudgetRisk::Unavailable),
                pause: true
            }
        );
        std::fs::remove_file(state_path).unwrap();
        assert_eq!(admit(&tracker), BudgetAdmission::ALLOW);
    }

    #[test]
    fn unreadable_period_cannot_cancel_a_known_stop_in_another_period() {
        for damaged in ["day", "month"] {
            let directory = TempDir::new().unwrap();
            let tracker = CostTracker::new(configuration("warn"), directory.path()).unwrap();
            let now = Utc::now();
            for (period, start) in [
                (BudgetPeriod::Day, now.date_naive()),
                (BudgetPeriod::Month, now.date_naive().with_day(1).unwrap()),
            ] {
                tracker
                    .reconcile(&ReconcileRequest {
                        account: "fixture".into(),
                        period,
                        period_start: start,
                        through: now,
                        reported: "1.10".parse().unwrap(),
                        whole_ledger: true,
                        replace: None,
                    })
                    .unwrap();
            }
            let db =
                rusqlite::Connection::open(directory.path().join("state/cost-checkpoints.sqlite3"))
                    .unwrap();
            assert_eq!(
                db.execute(
                    "UPDATE checkpoints SET recorded_at='damaged' WHERE kind=?1",
                    [damaged]
                )
                .unwrap(),
                1
            );
            for mode in ["warn", "block"] {
                tracker.update_config(configuration(mode));
                assert_eq!(
                    admit(&tracker),
                    BudgetAdmission {
                        risk: Some(BudgetRisk::Depleted),
                        pause: true
                    },
                    "mode={mode} damaged={damaged}"
                );
            }
        }
    }

    #[test]
    fn unreadable_ledger_cannot_hide_an_outstanding_bounded_projection() {
        let directory = TempDir::new().unwrap();
        std::fs::write(
            directory.path().join("state"),
            b"test directory is unavailable",
        )
        .unwrap();
        let mut config = configuration("block");
        config
            .enforcement
            .request_max_usd
            .insert(format!("{PROFILE}/{MODEL}"), 0.6);
        let tracker = CostTracker::get_or_init_global(config, directory.path()).unwrap();
        assert_eq!(
            admit(&tracker),
            BudgetAdmission {
                risk: Some(BudgetRisk::Unavailable),
                pause: false
            }
        );
        assert_eq!(
            admit(&tracker),
            BudgetAdmission {
                risk: Some(BudgetRisk::ProjectedLimit),
                pause: true
            }
        );
    }

    #[test]
    fn scope_model_and_opaque_calls_cannot_borrow_a_cap() {
        let directory = TempDir::new().unwrap();
        let tracker = CostTracker::new(configuration("pause_on_risk"), directory.path()).unwrap();
        for (provider, model, precise) in [
            (PROFILE, MODEL, false),
            ("other.fixture", MODEL, true),
            ("fixture", MODEL, true),
            (PROFILE, "other", true),
        ] {
            assert_eq!(
                tracker.admit_provider_send(Some(Uuid::new_v4()), provider, model, precise, None),
                BudgetAdmission {
                    risk: Some(BudgetRisk::UnknownRequestCost),
                    pause: true
                }
            );
        }
        assert_eq!(admit(&tracker), BudgetAdmission::ALLOW);
    }
}
