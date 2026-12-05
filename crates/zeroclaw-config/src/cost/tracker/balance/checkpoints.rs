use super::{Adjustment, BudgetPeriod, CostStorage, ReconcileRequest, Statements};
use anyhow::{Context, Result, ensure};
use chrono::{DateTime, SecondsFormat, Utc};
use rusqlite::{Connection, OpenFlags, OptionalExtension, Row, TransactionBehavior, params};
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
};

const FIELDS: &str =
    "id, account, through, recorded_at, reported_micros, local_usd, supersedes, whole_ledger";
const SCHEMA: &str = "CREATE TABLE IF NOT EXISTS checkpoints (
    seq INTEGER PRIMARY KEY, id TEXT UNIQUE NOT NULL, account TEXT NOT NULL,
    kind TEXT NOT NULL, period_start TEXT NOT NULL, currency TEXT NOT NULL DEFAULT 'USD' CHECK(currency='USD'),
    through TEXT NOT NULL, recorded_at TEXT NOT NULL, reported_micros INTEGER NOT NULL CHECK(reported_micros>=0),
    local_usd REAL NOT NULL, supersedes TEXT UNIQUE REFERENCES checkpoints(id), whole_ledger INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS checkpoint_period ON checkpoints(kind, period_start, account, through, seq);";

pub(in super::super) fn db_path(ledger: &Path) -> PathBuf {
    ledger.with_file_name("cost-checkpoints.sqlite3")
}

fn stamp(time: DateTime<Utc>) -> String {
    time.to_rfc3339_opts(SecondsFormat::Nanos, true)
}

fn adjustment(row: &Row<'_>) -> rusqlite::Result<Adjustment> {
    let date = |column| -> rusqlite::Result<DateTime<Utc>> {
        let text: String = row.get(column)?;
        text.parse().map_err(|e| {
            rusqlite::Error::FromSqlConversionFailure(
                column,
                rusqlite::types::Type::Text,
                Box::new(e),
            )
        })
    };
    let micros: i64 = row.get(4)?;
    let reported_usd = micros as f64 / 1_000_000.0;
    let local_at_entry_usd = row.get(5)?;
    Ok(Adjustment {
        id: row.get(0)?,
        account: row.get(1)?,
        through: date(2)?,
        recorded_at: date(3)?,
        reported_usd,
        local_at_entry_usd,
        adjustment_at_entry_usd: reported_usd - local_at_entry_usd,
        supersedes: row.get(6)?,
        whole_ledger: row.get(7)?,
        active: false,
    })
}

pub(super) fn read(
    ledger: &Path,
    period: BudgetPeriod,
    start: DateTime<Utc>,
    as_of: DateTime<Utc>,
) -> Result<Statements> {
    let path = db_path(ledger);
    let empty = || Statements {
        active: BTreeMap::new(),
        history: Vec::new(),
    };
    if !path.try_exists()? {
        return Ok(empty());
    }
    let mut db = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    let tx = db.transaction()?;
    // A reader may open the new file while the first writer is still creating its schema.
    if !tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type='table' AND name='checkpoints')",
        [],
        |r| r.get::<_, bool>(0),
    )? {
        return Ok(empty());
    }
    let select = format!(
        "SELECT {FIELDS} FROM checkpoints WHERE kind=?1 AND period_start=?2 AND through<=?3"
    );
    let args = params![period.name(), start.date_naive().to_string(), stamp(as_of)];
    let active_sql = format!(
        "SELECT {FIELDS} FROM (
        SELECT *, row_number() OVER (PARTITION BY account ORDER BY through DESC, seq DESC) AS rank
        FROM checkpoints WHERE kind=?1 AND period_start=?2 AND through<=?3
    ) WHERE rank=1"
    );
    let mut active = BTreeMap::new();
    for row in tx.prepare(&active_sql)?.query_map(args, adjustment)? {
        let mut row = row?;
        row.active = true;
        active.insert(row.account.clone(), row);
    }
    let mut history = Vec::new();
    for row in tx
        .prepare(&format!("{select} ORDER BY seq DESC LIMIT 50"))?
        .query_map(args, adjustment)?
    {
        let mut row = row?;
        row.active = active.get(&row.account).is_some_and(|a| a.id == row.id);
        history.push(row);
    }
    Ok(Statements { active, history })
}

pub(super) fn append(
    storage: &CostStorage,
    req: &ReconcileRequest,
    start: DateTime<Utc>,
    now: DateTime<Utc>,
) -> Result<Adjustment> {
    let mut db = Connection::open(db_path(&storage.path))?;
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    tx.execute_batch(SCHEMA)?;
    let period = req.period.name();
    let start_key = start.date_naive().to_string();
    let through = stamp(req.through);
    let select = format!(
        "SELECT {FIELDS}, reported_micros FROM checkpoints
        WHERE kind=?1 AND period_start=?2 AND account=?3 AND through=?4 ORDER BY seq DESC LIMIT 1"
    );
    let previous = tx
        .query_row(
            &select,
            params![period, start_key, req.account, through],
            |r| Ok((adjustment(r)?, r.get::<_, i64>(8)?)),
        )
        .optional()?;
    if let Some((revision, micros)) = &previous {
        if *micros == req.reported.0 && revision.whole_ledger == req.whole_ledger {
            return Ok(revision.clone());
        }
        ensure!(
            req.replace.as_deref() == Some(revision.id.as_str()),
            "this cutoff already has revision {}; pass --replace with its current ID",
            revision.id
        );
    } else {
        ensure!(
            req.replace.is_none(),
            "the requested revision does not exist at this cutoff"
        );
    }
    // A whole-ledger declaration covers unassigned rows from the period start. Its coverage
    // cannot overlap another account's statement, even when submitted out of cutoff order.
    let conflicting: bool = tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM checkpoints AS c
        WHERE kind=?1 AND period_start=?2 AND account<>?3 AND (whole_ledger OR ?4)
        AND NOT EXISTS(SELECT 1 FROM checkpoints AS n WHERE n.supersedes=c.id))",
        params![period, start_key, req.account, req.whole_ledger],
        |r| r.get(0),
    )?;
    ensure!(
        !conflicting,
        "whole-ledger coverage conflicts with another account checkpoint"
    );
    let mut local = 0.0;
    let mut ambiguous = false;
    let rejected = storage.for_each_record(|row| {
        if row.usage.timestamp < start || row.usage.timestamp > req.through {
            return;
        }
        match row.billing_account.as_deref() {
            Some(account) if account == req.account => local += row.usage.cost_usd,
            None if req.whole_ledger => local += row.usage.cost_usd,
            None => ambiguous = true,
            Some(_) if req.whole_ledger => ambiguous = true,
            Some(_) => {}
        }
    })?;
    ensure!(
        rejected == 0,
        "cost ledger contains unreadable records; checkpoint coverage is uncertain"
    );
    ensure!(
        !ambiguous,
        "account coverage is ambiguous; --whole-ledger requires a single account through the cutoff"
    );
    ensure!(
        local.is_finite(),
        "local spend is outside the supported range"
    );
    let id = uuid::Uuid::new_v4().to_string();
    let prior_id = previous.map(|(r, _)| r.id);
    tx.execute("INSERT INTO checkpoints (id,account,kind,period_start,through,recorded_at,reported_micros,local_usd,supersedes,whole_ledger)
                VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10)",
        params![id, req.account, period, start_key, through, stamp(now), req.reported.0, local, prior_id, req.whole_ledger])?;
    let receipt = tx.query_row(
        &format!("SELECT {FIELDS} FROM checkpoints WHERE id=?1"),
        [&id],
        adjustment,
    )?;
    tx.commit()
        .context("could not commit the billing checkpoint")?;
    Ok(receipt)
}
