use super::*;
use crate::cost::{BudgetCheck, TokenUsage};
use crate::schema::CostConfig;
use chrono::{Duration, TimeZone};
use std::{path::Path, sync::Arc};

fn open(dir: &Path) -> CostTracker {
    CostTracker::new(
        CostConfig {
            enabled: true,
            daily_limit_usd: 10.0,
            monthly_limit_usd: 10.0,
            ..Default::default()
        },
        dir,
    )
    .unwrap()
}
fn at(hour: u32) -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2024, 3, 4, hour, 0, 0).unwrap()
}
fn record(t: &CostTracker, account: Option<&str>, chat: &str, time: DateTime<Utc>, usd: f64) {
    let mut usage = TokenUsage::new("test", 1, 0, 0, 0.0, 0.0, 0.0);
    usage.timestamp = time;
    usage.cost_usd = usd;
    t.record_usage_for_account(usage, Some("agent"), None, Some(chat.into()), account)
        .unwrap();
}
fn statement(through: DateTime<Utc>, amount: &str) -> ReconcileRequest {
    ReconcileRequest {
        account: "studio".into(),
        period: BudgetPeriod::Month,
        period_start: through.date_naive().with_day(1).unwrap(),
        through,
        reported: amount.parse().unwrap(),
        whole_ledger: false,
        replace: None,
    }
}
fn near(actual: f64, wanted: f64) {
    assert!((actual - wanted).abs() < 1e-8, "{actual} != {wanted}");
}

#[test]
fn cutoff_restart_resubmission_late_usage_and_revision() {
    let dir = tempfile::tempdir().unwrap();
    let tracker = open(dir.path());
    let ledger = dir.path().join("state/costs.jsonl");
    record(&tracker, Some("studio"), "chat-a", at(12), 5.0);
    record(&tracker, Some("studio"), "chat-b", at(14), 4.0);
    let raw = std::fs::read(&ledger).unwrap();
    let mut req = statement(at(14), "7.80");
    let first = tracker.reconcile(&req).unwrap();
    near(first.revision.adjustment_at_entry_usd, -1.20);
    assert_eq!(raw, std::fs::read(&ledger).unwrap());
    record(&tracker, Some("studio"), "chat-b", at(15), 0.60);
    let restarted = open(dir.path());
    let b = restarted
        .budget_balance_at(BudgetPeriod::Month, at(16))
        .unwrap();
    near(b.confirmed_spend_usd, 7.80);
    near(b.estimated_spend_usd, 0.60);
    near(b.effective_spend_usd, 8.40);
    near(b.remaining_usd, 1.60);
    assert_eq!(b.estimated_requests, 1);
    assert_eq!(b.adjustments.len(), 1);
    req.reported = "7.8000".parse().unwrap();
    assert_eq!(
        restarted.reconcile(&req).unwrap().revision.id,
        first.revision.id
    );
    record(&restarted, Some("studio"), "chat-a", at(13), 1.0);
    let late = tracker
        .budget_balance_at(BudgetPeriod::Month, at(16))
        .unwrap();
    near(late.raw_spend_usd, 10.6);
    near(late.remaining_usd, 1.6);
    near(late.adjustment_usd, -2.2);
    req.reported = "9.70".parse().unwrap();
    assert!(tracker.reconcile(&req).is_err());
    req.replace = Some(first.revision.id.clone());
    let revision = tracker.reconcile(&req).unwrap().revision;
    assert_eq!(
        revision.supersedes.as_deref(),
        Some(first.revision.id.as_str())
    );
    let up = restarted
        .budget_balance_at(BudgetPeriod::Month, at(16))
        .unwrap();
    near(up.remaining_usd, -0.30);
    assert_eq!(up.adjustments.len(), 2);
    assert!(up.adjustments[0].active);
    assert!(!up.adjustments[1].active);
    assert!(tracker.reconcile(&statement(at(14), "7.80")).is_err());
    assert_eq!(std::fs::read_to_string(ledger).unwrap().lines().count(), 4);
}

#[test]
fn other_accounts_older_cutoffs_and_utc_windows_stay_independent() {
    let dir = tempfile::tempdir().unwrap();
    let t = open(dir.path());
    record(&t, Some("studio"), "a", at(12), 4.0);
    record(&t, Some("other"), "b", at(13), 1.0);
    record(&t, Some("studio"), "a", at(16), 0.5);
    t.reconcile(&statement(at(15), "6")).unwrap();
    t.reconcile(&statement(at(14), "3")).unwrap(); // submitted after the newer cutoff
    near(
        t.budget_balance_at(BudgetPeriod::Month, at(17))
            .unwrap()
            .effective_spend_usd,
        7.5,
    );
    near(
        t.budget_balance_at(BudgetPeriod::Month, at(14))
            .unwrap()
            .effective_spend_usd,
        4.0,
    );
    near(
        t.budget_balance_at(BudgetPeriod::Day, at(17))
            .unwrap()
            .effective_spend_usd,
        5.5,
    );
    near(
        t.budget_balance_at(BudgetPeriod::Month, at(17) + Duration::days(32))
            .unwrap()
            .effective_spend_usd,
        0.0,
    );
}

#[test]
fn legacy_requires_a_declaration_and_conflicting_late_rows_keep_their_cost() {
    let dir = tempfile::tempdir().unwrap();
    let t = open(dir.path());
    record(&t, None, "legacy", at(11), 9.0);
    let mut req = statement(at(14), "7.80");
    assert!(t.reconcile(&req).is_err());
    req.whole_ledger = true;
    t.reconcile(&req).unwrap();
    let mut other = statement(at(13), "3");
    other.account = "other".into();
    assert!(t.reconcile(&other).is_err());
    record(&t, Some("other"), "other", at(12), 2.0);
    let balance = t.budget_balance_at(BudgetPeriod::Month, at(17)).unwrap();
    assert!(!balance.coverage_complete);
    near(balance.effective_spend_usd, 9.80);
}

#[test]
fn live_budget_guard_sees_another_processes_checkpoint_without_reload() {
    let dir = tempfile::tempdir().unwrap();
    let daemon = open(dir.path());
    let cli = open(dir.path());
    let now = Utc::now();
    record(&daemon, Some("studio"), "a", now, 9.0);
    assert!(!matches!(
        daemon.check_budget(0.0).unwrap(),
        BudgetCheck::Exceeded { .. }
    ));
    let req = statement(now, "12");
    cli.reconcile(&req).unwrap();
    assert!(matches!(
        daemon.check_budget(0.0).unwrap(),
        BudgetCheck::Exceeded {
            period: crate::cost::UsagePeriod::Month,
            ..
        }
    ));
}

#[test]
fn concurrent_repeated_entries_create_one_revision() {
    let dir = tempfile::tempdir().unwrap();
    let first = open(dir.path());
    let second = open(dir.path());
    let barrier = Arc::new(std::sync::Barrier::new(2));
    let b = Arc::clone(&barrier);
    let a = std::thread::spawn(move || {
        b.wait();
        first
            .reconcile(&statement(at(14), "7.80"))
            .unwrap()
            .revision
            .id
    });
    barrier.wait();
    let id = second
        .reconcile(&statement(at(14), "7.8"))
        .unwrap()
        .revision
        .id;
    assert_eq!(a.join().unwrap(), id);
    assert_eq!(
        second
            .budget_balance_at(BudgetPeriod::Month, at(17))
            .unwrap()
            .adjustments
            .len(),
        1
    );
}

#[test]
fn reported_amount_parser_is_exact_and_rejects_invalid_currency_inputs() {
    assert_eq!("0.000001".parse::<ReportedUsd>().unwrap().0, 1);
    assert_eq!(
        "7.8".parse::<ReportedUsd>().unwrap(),
        "7.800000".parse().unwrap()
    );
    for invalid in [
        "NaN",
        "inf",
        "-0.01",
        "9.0123456",
        "99999999999999999",
        "1e3",
        ".5",
    ] {
        assert!(invalid.parse::<ReportedUsd>().is_err(), "{invalid}");
    }
}

#[test]
fn repeated_checks_and_new_rows_reuse_the_complete_ledger_prefix() {
    let dir = tempfile::tempdir().unwrap();
    let t = open(dir.path());
    let cli = open(dir.path());
    let scans = || t.lock_storage().balances.borrow().full_scans;
    let balance = |when| t.budget_balance_at(BudgetPeriod::Month, when).unwrap();
    record(&t, Some("studio"), "a", at(12), 9.0);
    near(balance(at(14)).effective_spend_usd, 9.0);
    assert_eq!(scans(), 1);
    near(balance(at(15)).effective_spend_usd, 9.0);
    record(&cli, Some("studio"), "b", at(15), 0.60);
    near(balance(at(16)).effective_spend_usd, 9.60);
    assert_eq!(scans(), 1);
    cli.reconcile(&statement(at(14), "7.80")).unwrap();
    near(balance(at(16)).remaining_usd, 1.60);
    assert_eq!(scans(), 2);
    record(&cli, Some("studio"), "a", at(13), 1.0);
    record(&cli, Some("studio"), "a", at(17), 0.20);
    near(balance(at(16)).remaining_usd, 1.60);
    near(balance(at(16)).raw_spend_usd, 10.60);
    assert_eq!(scans(), 2);
    near(balance(at(17)).remaining_usd, 1.40);
    // A row first observed in the future becomes visible exactly at its occurrence.
    near(balance(at(16)).remaining_usd, 1.60);
}

#[test]
fn replacement_and_torn_ledger_tail_do_not_reuse_stale_totals() {
    use std::io::Write;
    let dir = tempfile::tempdir().unwrap();
    let t = open(dir.path());
    let balance = || t.budget_balance_at(BudgetPeriod::Month, at(16)).unwrap();
    record(&t, Some("studio"), "a", at(12), 1.0);
    near(balance().effective_spend_usd, 1.0);
    let ledger = dir.path().join("state/costs.jsonl");
    let line = std::fs::read(&ledger).unwrap();
    let mut f = std::fs::OpenOptions::new()
        .append(true)
        .open(&ledger)
        .unwrap();
    f.write_all(&line[..12]).unwrap();
    assert!(!balance().coverage_complete);
    f.write_all(&line[12..]).unwrap();
    assert!(balance().coverage_complete);
    near(balance().effective_spend_usd, 2.0);
    std::fs::rename(&ledger, ledger.with_extension("saved")).unwrap();
    record(&t, Some("studio"), "a", at(13), 3.0);
    near(balance().effective_spend_usd, 3.0);
}

#[test]
fn adjustment_history_is_bounded_independently_of_active_accounts() {
    let dir = tempfile::tempdir().unwrap();
    let t = open(dir.path());
    let mut other = statement(at(12), "1.00");
    other.account = "other".into();
    t.reconcile(&other).unwrap();
    let mut req = statement(at(14), "0");
    for n in 0..51 {
        req.reported = n.to_string().parse().unwrap();
        req.replace = Some(t.reconcile(&req).unwrap().revision.id);
    }
    let b = t.budget_balance_at(BudgetPeriod::Month, at(16)).unwrap();
    assert_eq!(b.adjustments.len(), 50);
    assert_eq!(b.active_checkpoints, 2);
    near(b.confirmed_spend_usd, 51.0);
    assert!(!b.adjustments.iter().any(|r| r.account == "other"));
    assert!(t.reconcile(&other).unwrap().revision.active);
}

#[test]
fn balance_distinguishes_reported_free_estimated_free_partial_and_unknown() {
    use crate::cost::{AttemptEvidence, CostSource, TokenPresence, UsageStatus};
    let dir = tempfile::tempdir().unwrap();
    let tracker = open(dir.path());
    for (source, amount) in [
        (CostSource::ProviderReported, 0.0),
        (CostSource::ProviderReported, 0.22),
        (CostSource::Estimated, 0.0),
        (CostSource::PartialEstimate, 0.11),
        (CostSource::Unknown, 0.0),
    ] {
        let mut usage = TokenUsage::new("model", 0, 0, 0, 0.0, 0.0, 0.0);
        usage.timestamp = at(12);
        usage.cost_usd = amount;
        let id = uuid::Uuid::new_v4();
        let evidence = AttemptEvidence {
            turn_id: None,
            call_id: id.to_string(),
            attempt_ordinal: 1,
            provider_ref: "custom.fixture".into(),
            accepted: true,
            usage_status: UsageStatus::Missing,
            cost_source: source,
            observed: TokenPresence {
                input: false,
                output: false,
                cached_input: false,
                cache_creation_input: false,
            },
        };
        tracker
            .record_attempt_usage(usage, None, None, None, (id, evidence), Some("studio"))
            .unwrap();
    }
    let snapshot = tracker
        .budget_balance_at(BudgetPeriod::Month, at(16))
        .unwrap();
    near(snapshot.confirmed_spend_usd, 0.22);
    near(snapshot.estimated_spend_usd, 0.11);
    assert_eq!(snapshot.estimated_requests, 2);
    assert_eq!(snapshot.partial_requests, 1);
    assert_eq!(snapshot.unresolved_requests, 2);
    assert!(!snapshot.pricing_complete);
    tracker.reconcile(&statement(at(14), "0.50")).unwrap();
    let corrected = tracker
        .budget_balance_at(BudgetPeriod::Month, at(16))
        .unwrap();
    near(corrected.confirmed_spend_usd, 0.50);
    assert_eq!(corrected.unresolved_requests, 0);
    assert_eq!(corrected.estimated_requests, 0);
    assert!(corrected.pricing_complete);
}
