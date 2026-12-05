#[allow(unused_imports)]
pub use zeroclaw_runtime::cost::*;

use anyhow::{Context, Result, ensure};
use chrono::{DateTime, NaiveDate, Utc};
use clap::{Subcommand, ValueEnum};
use zeroclaw_config::schema::Config;
use zeroclaw_runtime::i18n::{
    get_required_cli_string as tr, get_required_cli_string_with_args as tr_args,
};

#[derive(Clone, Copy, Debug, ValueEnum)]
pub(crate) enum PeriodArg {
    Day,
    Month,
}

impl From<PeriodArg> for BudgetPeriod {
    fn from(value: PeriodArg) -> Self {
        match value {
            PeriodArg::Day => Self::Day,
            PeriodArg::Month => Self::Month,
        }
    }
}

#[derive(Debug, Subcommand)]
pub(crate) enum CostCommand {
    /// Read the shared UTC budget balance.
    Balance {
        #[arg(long, value_enum)]
        period: PeriodArg,
        #[arg(long)]
        json: bool,
    },
    /// Record cumulative spend through an inclusive RFC3339 cutoff.
    Reconcile {
        /// Local billing-account alias declared on the serving profiles.
        #[arg(long)]
        account: String,
        /// UTC calendar day in YYYY-MM-DD form.
        #[arg(long, conflicts_with = "month", required_unless_present = "month")]
        day: Option<String>,
        /// UTC calendar month in YYYY-MM form.
        #[arg(long, conflicts_with = "day", required_unless_present = "day")]
        month: Option<String>,
        #[arg(long, value_parser = ["USD"])]
        currency: String,
        #[arg(long)]
        through: DateTime<chrono::FixedOffset>,
        /// Cumulative USD spend from the start of the selected period.
        #[arg(long)]
        spent: ReportedUsd,
        /// Declare that every local charge through the cutoff belongs to this account.
        #[arg(long)]
        whole_ledger: bool,
        /// ID of the current revision for a corrected statement at the same cutoff.
        #[arg(long)]
        replace: Option<String>,
        #[arg(long)]
        json: bool,
    },
}

pub(crate) fn status_balances(tracker: &CostTracker) -> Result<(BudgetBalance, BudgetBalance)> {
    let now = Utc::now();
    Ok((
        tracker.budget_balance_at(BudgetPeriod::Day, now)?,
        tracker.budget_balance_at(BudgetPeriod::Month, now)?,
    ))
}

fn print_balance(balance: &BudgetBalance) {
    let period = match balance.period {
        BudgetPeriod::Day => "day",
        BudgetPeriod::Month => "month",
    };
    println!(
        "{}",
        tr_args(
            "cli-cost-balance-line",
            &[
                ("period", period),
                ("spent", &format!("{:.2}", balance.effective_spend_usd)),
                ("limit", &format!("{:.2}", balance.limit_usd)),
                ("remaining", &format!("{:.2}", balance.remaining_usd))
            ]
        )
    );
    if !balance.pricing_complete || !balance.coverage_complete {
        println!("{}", tr("cli-cost-provisional"));
    }
}

pub(crate) fn run(command: CostCommand, config: &Config) -> Result<()> {
    ensure!(config.cost.enabled, "{}", tr("cli-cost-disabled"));
    let tracker = CostTracker::new(config.cost.clone(), &config.data_dir)?;
    match command {
        CostCommand::Balance { period, json } => {
            let balance = tracker.budget_balance(period.into())?;
            if json {
                println!("{}", serde_json::to_string(&balance)?);
            } else {
                print_balance(&balance);
            }
        }
        CostCommand::Reconcile {
            account,
            day,
            month,
            currency: _,
            through,
            spent,
            whole_ledger,
            replace,
            json,
        } => {
            ensure!(
                whole_ledger
                    || config
                        .providers
                        .models
                        .iter_entries()
                        .any(|(_, _, p)| p.billing_account.as_ref() == Some(&account)),
                "{}",
                tr("cli-cost-unbound-account")
            );
            let (period, start) = match (day, month) {
                (Some(day), None) => (BudgetPeriod::Day, day),
                (None, Some(month)) => (BudgetPeriod::Month, format!("{month}-01")),
                _ => anyhow::bail!("{}", tr("cli-cost-period-required")),
            };
            let period_start = NaiveDate::parse_from_str(&start, "%Y-%m-%d")
                .with_context(|| tr("cli-cost-invalid-date"))?;
            let receipt = tracker.reconcile(&ReconcileRequest {
                account,
                period,
                period_start,
                through: through.with_timezone(&Utc),
                reported: spent,
                whole_ledger,
                replace,
            })?;
            if json {
                println!("{}", serde_json::to_string(&receipt)?);
            } else {
                let row = &receipt.revision;
                println!(
                    "{}",
                    tr_args(
                        "cli-cost-receipt",
                        &[
                            ("account", &row.account),
                            ("reported", &row.reported_usd.to_string()),
                            ("through", &row.through.to_rfc3339()),
                            ("local", &row.local_at_entry_usd.to_string()),
                            ("revision", &row.id)
                        ]
                    )
                );
                print_balance(&receipt.balance);
            }
        }
    }
    Ok(())
}
