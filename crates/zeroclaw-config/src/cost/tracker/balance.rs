//! Shared UTC budget balances. Request rows and provider statements are distinct facts.
mod checkpoints;
mod projection;
pub(super) use projection::BalanceCache;
#[cfg(test)]
mod tests;

use super::{CostRecord, CostStorage, CostTracker};
use anyhow::{Context, Result, ensure};
use chrono::{DateTime, Datelike, Months, NaiveDate, Utc};
use serde::{Deserialize, Serialize};
use std::{collections::BTreeMap, str::FromStr};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(feature = "schema-export", derive(schemars::JsonSchema))]
pub enum BudgetPeriod {
    Day,
    Month,
}

impl BudgetPeriod {
    fn limit(self, config: &crate::schema::CostConfig) -> f64 {
        match self {
            Self::Day => config.daily_limit_usd,
            Self::Month => config.monthly_limit_usd,
        }
    }

    fn name(self) -> &'static str {
        match self {
            Self::Day => "day",
            Self::Month => "month",
        }
    }

    fn bounds(self, date: NaiveDate) -> Result<(DateTime<Utc>, DateTime<Utc>)> {
        let (start, end) = match self {
            Self::Day => (date, date.succ_opt()),
            Self::Month => {
                let start = date.with_day(1).context("invalid budget month")?;
                (start, start.checked_add_months(Months::new(1)))
            }
        };
        let midnight = |day: NaiveDate| day.and_time(chrono::NaiveTime::MIN).and_utc();
        Ok((
            midnight(start),
            midnight(end.context("budget period out of range")?),
        ))
    }
}

/// Provider-entered dollars kept exactly to six decimal places. Request charges retain their precision.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ReportedUsd(i64);

impl FromStr for ReportedUsd {
    type Err = anyhow::Error;

    fn from_str(value: &str) -> Result<Self> {
        let (dollars, fraction) = value.split_once('.').unwrap_or((value, ""));
        ensure!(
            !dollars.is_empty()
                && dollars.bytes().all(|c| c.is_ascii_digit())
                && fraction.len() <= 6
                && fraction.bytes().all(|c| c.is_ascii_digit()),
            "expected a non-negative USD decimal with at most six fractional digits"
        );
        let whole = dollars.parse::<i64>()?;
        let micros = format!("{fraction:0<6}").parse::<i64>()?;
        whole
            .checked_mul(1_000_000)
            .and_then(|v| v.checked_add(micros))
            .map(Self)
            .context("reported spend is out of range")
    }
}

pub struct ReconcileRequest {
    pub account: String,
    pub period: BudgetPeriod,
    pub period_start: NaiveDate,
    pub through: DateTime<Utc>,
    pub reported: ReportedUsd,
    pub whole_ledger: bool,
    pub replace: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
#[cfg_attr(feature = "schema-export", derive(schemars::JsonSchema))]
pub struct Adjustment {
    pub id: String,
    pub account: String,
    #[cfg_attr(feature = "schema-export", schemars(with = "String"))]
    pub through: DateTime<Utc>,
    #[cfg_attr(feature = "schema-export", schemars(with = "String"))]
    pub recorded_at: DateTime<Utc>,
    pub reported_usd: f64,
    pub local_at_entry_usd: f64,
    pub adjustment_at_entry_usd: f64,
    pub supersedes: Option<String>,
    pub whole_ledger: bool,
    pub active: bool,
}

#[derive(Debug, Serialize)]
#[cfg_attr(feature = "schema-export", derive(schemars::JsonSchema))]
pub struct BudgetBalance {
    pub period: BudgetPeriod,
    pub scope: &'static str,
    pub currency: &'static str,
    #[cfg_attr(feature = "schema-export", schemars(with = "String"))]
    pub period_start: DateTime<Utc>,
    #[cfg_attr(feature = "schema-export", schemars(with = "String"))]
    pub period_end: DateTime<Utc>,
    #[cfg_attr(feature = "schema-export", schemars(with = "String"))]
    pub as_of: DateTime<Utc>,
    pub limit_usd: f64,
    pub raw_spend_usd: f64,
    pub adjustment_usd: f64,
    pub effective_spend_usd: f64,
    pub remaining_usd: f64,
    pub checkpoint_spend_usd: f64,
    pub reported_request_usd: f64,
    pub confirmed_spend_usd: f64,
    pub estimated_spend_usd: f64,
    pub estimated_requests: u64,
    pub unresolved_requests: u64,
    pub partial_requests: u64,
    pub pricing_complete: bool,
    pub coverage_complete: bool,
    pub reconciled: bool,
    pub active_checkpoints: usize,
    #[cfg_attr(feature = "schema-export", schemars(with = "Option<String>"))]
    pub latest_cutoff: Option<DateTime<Utc>>,
    pub adjustments: Vec<Adjustment>,
}

#[derive(Debug, Serialize)]
pub struct ReconciliationReceipt {
    pub revision: Adjustment,
    pub balance: BudgetBalance,
}

impl CostTracker {
    pub fn budget_balance(&self, period: BudgetPeriod) -> Result<BudgetBalance> {
        self.budget_balance_at(period, Utc::now())
    }

    pub fn budget_balance_at(
        &self,
        period: BudgetPeriod,
        as_of: DateTime<Utc>,
    ) -> Result<BudgetBalance> {
        let config = self.config_snapshot();
        let limit = period.limit(&config);
        self.lock_storage().budget_balance_at(period, as_of, limit)
    }

    pub fn reconcile(&self, req: &ReconcileRequest) -> Result<ReconciliationReceipt> {
        let now = Utc::now();
        ensure!(self.is_enabled(), "cost tracking is disabled");
        crate::helpers::validate_alias_key(&req.account).map_err(anyhow::Error::msg)?;
        let (start, end) = req.period.bounds(req.period_start)?;
        ensure!(
            req.period_start == start.date_naive(),
            "expected the first day of the billing period"
        );
        ensure!(
            start <= req.through && req.through < end && req.through <= now,
            "cutoff must be inside the selected UTC period and no later than now"
        );
        let config = self.config_snapshot();
        let limit = req.period.limit(&config);
        let storage = self.lock_storage();
        storage.ensure_open()?;
        let mut revision = checkpoints::append(&storage, req, start, now)?;
        let as_of = now.min(end - chrono::Duration::nanoseconds(1));
        let state = checkpoints::read(&storage.path, req.period, start, as_of)?;
        revision.active = state
            .active
            .get(&req.account)
            .is_some_and(|r| r.id == revision.id);
        let balance = summarize(&storage, state, req.period, start, end, as_of, limit)?;
        Ok(ReconciliationReceipt { revision, balance })
    }
}

impl CostStorage {
    pub(super) fn budget_balance_at(
        &self,
        period: BudgetPeriod,
        as_of: DateTime<Utc>,
        limit: f64,
    ) -> Result<BudgetBalance> {
        self.ensure_open()?;
        let (start, end) = period.bounds(as_of.date_naive())?;
        let state = checkpoints::read(&self.path, period, start, as_of)?;
        summarize(self, state, period, start, end, as_of, limit)
    }

    pub(super) fn has_checkpoints(&self) -> Result<bool> {
        Ok(checkpoints::db_path(&self.path).try_exists()?)
    }
}

struct Statements {
    active: BTreeMap<String, Adjustment>,
    history: Vec<Adjustment>,
}

fn summarize(
    storage: &CostStorage,
    statements: Statements,
    period: BudgetPeriod,
    start: DateTime<Utc>,
    end: DateTime<Utc>,
    as_of: DateTime<Utc>,
    limit: f64,
) -> Result<BudgetBalance> {
    let Statements { active, history } = statements;
    let latest_cutoff = active.values().map(|r| r.through).max();
    let checkpoint_spend_usd: f64 = active.values().map(|r| r.reported_usd).sum();
    let projection::Totals {
        raw_spend_usd,
        reported_request_usd,
        estimated_spend_usd,
        estimated_requests,
        unresolved_requests,
        partial_requests,
        ambiguous_coverage,
        rejected,
        ..
    } = storage
        .balances
        .borrow_mut()
        .read(storage, period, start, end, as_of, &active)?;
    let confirmed_spend_usd = checkpoint_spend_usd + reported_request_usd;
    let effective_spend_usd = confirmed_spend_usd + estimated_spend_usd;
    ensure!(
        effective_spend_usd.is_finite() && raw_spend_usd.is_finite() && limit.is_finite(),
        "budget amounts are outside the supported range"
    );
    Ok(BudgetBalance {
        period,
        scope: "shared",
        currency: "USD",
        period_start: start,
        period_end: end,
        as_of,
        limit_usd: limit,
        raw_spend_usd,
        adjustment_usd: effective_spend_usd - raw_spend_usd,
        effective_spend_usd,
        remaining_usd: limit - effective_spend_usd,
        checkpoint_spend_usd,
        reported_request_usd,
        confirmed_spend_usd,
        estimated_spend_usd,
        estimated_requests,
        unresolved_requests,
        partial_requests,
        pricing_complete: unresolved_requests == 0,
        coverage_complete: !ambiguous_coverage && rejected == 0,
        reconciled: !active.is_empty(),
        active_checkpoints: active.len(),
        latest_cutoff,
        adjustments: history,
    })
}

struct ChargeEvidence {
    provider_reported: bool,
    unresolved: bool,
    partial: bool,
}

fn charge_evidence(row: &CostRecord) -> ChargeEvidence {
    use crate::cost::CostSource;
    let source = row.cost_source();
    let (unresolved, partial) = match source {
        CostSource::ProviderReported | CostSource::Estimated => (false, false),
        CostSource::PartialEstimate => (true, true),
        CostSource::Unknown => (true, false),
        CostSource::Legacy => {
            let incomplete = !row.usage.pricing_available || row.usage.unpriced_tokens > 0;
            (
                incomplete || row.known_cost_usd().is_none(),
                incomplete && row.usage.cost_usd > 0.0,
            )
        }
    };
    ChargeEvidence {
        provider_reported: source == CostSource::ProviderReported,
        unresolved,
        partial,
    }
}
