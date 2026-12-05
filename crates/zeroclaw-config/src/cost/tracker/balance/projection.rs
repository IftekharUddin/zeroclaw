use super::{Adjustment, BudgetPeriod, CostStorage, charge_evidence};
use anyhow::Result;
use chrono::{DateTime, Utc};
use std::collections::BTreeMap;
use std::fs::Metadata;
use std::io::{BufReader, Read, Seek, SeekFrom};
use std::time::SystemTime;

/// This view has no durable state. The JSONL and immutable statement revisions are authoritative.
#[derive(Default)]
pub(in super::super) struct BalanceCache {
    day: Option<Projection>,
    month: Option<Projection>,
    #[cfg(test)]
    pub(super) full_scans: usize,
}

struct Projection {
    start: DateTime<Utc>,
    as_of: DateTime<Utc>,
    revisions: Vec<String>,
    file: FileStamp,
    totals: Totals,
}

#[derive(Default, Clone, Copy)]
pub(super) struct Totals {
    pub raw_spend_usd: f64,
    pub reported_request_usd: f64,
    pub estimated_spend_usd: f64,
    pub estimated_requests: u64,
    pub unresolved_requests: u64,
    pub partial_requests: u64,
    pub ambiguous_coverage: bool,
    pub rejected: usize,
    // A future-dated record previously skipped can become eligible as the clock advances.
    next_event: Option<DateTime<Utc>>,
}

struct FileStamp {
    len: u64,
    modified: Option<SystemTime>,
    #[cfg(unix)]
    inode: (u64, u64),
    #[cfg(not(unix))]
    created: Option<SystemTime>,
}

impl FileStamp {
    fn new(metadata: &Metadata) -> Self {
        #[cfg(unix)]
        use std::os::unix::fs::MetadataExt;
        Self {
            len: metadata.len(),
            modified: metadata.modified().ok(),
            #[cfg(unix)]
            inode: (metadata.dev(), metadata.ino()),
            #[cfg(not(unix))]
            created: metadata.created().ok(),
        }
    }

    fn continues(&self, previous: &Self) -> bool {
        #[cfg(unix)]
        let same_file = self.inode == previous.inode;
        #[cfg(not(unix))]
        let same_file = self.created.is_some() && self.created == previous.created;
        same_file
            && (self.len > previous.len
                || (self.len == previous.len
                    && self.modified.is_some()
                    && self.modified == previous.modified))
    }
}

impl BalanceCache {
    pub(super) fn read(
        &mut self,
        storage: &CostStorage,
        period: BudgetPeriod,
        start: DateTime<Utc>,
        end: DateTime<Utc>,
        as_of: DateTime<Utc>,
        active: &BTreeMap<String, Adjustment>,
    ) -> Result<Totals> {
        let slot = match period {
            BudgetPeriod::Day => &mut self.day,
            BudgetPeriod::Month => &mut self.month,
        };
        let Some(mut file) = storage.open_ledger()? else {
            *slot = None;
            return Ok(Totals::default());
        };
        let stamp = FileStamp::new(&file.metadata()?);
        let previous = slot.as_ref().filter(|p| {
            p.start == start
                && p.as_of <= as_of
                && p.totals.next_event.is_none_or(|event| as_of < event)
                && stamp.continues(&p.file)
                && p.revisions.iter().eq(active.values().map(|a| &a.id))
        });
        if let Some(p) = previous
            && p.file.len == stamp.len
        {
            return Ok(p.totals);
        }
        #[cfg(test)]
        if previous.is_none() {
            self.full_scans += 1;
        }
        let (offset, mut totals) =
            previous.map_or((0, Totals::default()), |p| (p.file.len, p.totals));
        // A concurrently appended or damaged last line must be reread on the next call.
        // Bound the read to the size sampled above so a racing append cannot be counted twice.
        let terminated = if stamp.len == 0 {
            true
        } else {
            file.seek(SeekFrom::Start(stamp.len - 1))?;
            let mut last = [0];
            file.read_exact(&mut last)?;
            last[0] == b'\n'
        };
        file.seek(SeekFrom::Start(offset))?;
        let whole = active.values().find(|r| r.whole_ledger);
        let latest_cutoff = active.values().map(|r| r.through).max();
        let rejected =
            storage.visit_records(BufReader::new(file.take(stamp.len - offset)), |row| {
                let time = row.usage.timestamp;
                if time < start || time >= end {
                    return;
                }
                if time > as_of {
                    totals.next_event = Some(totals.next_event.map_or(time, |next| next.min(time)));
                    return;
                }
                totals.raw_spend_usd += row.usage.cost_usd;
                let account = row.billing_account.as_deref();
                let statement = match account {
                    Some(name) => active.get(name),
                    None => whole,
                };
                if statement.is_some_and(|r| time <= r.through) {
                    return;
                }
                if (account.is_none() && latest_cutoff.is_some_and(|cutoff| time <= cutoff))
                    || whole
                        .is_some_and(|r| time <= r.through && account != Some(r.account.as_str()))
                {
                    totals.ambiguous_coverage = true;
                }
                let charge = charge_evidence(&row);
                if charge.provider_reported {
                    totals.reported_request_usd += row.usage.cost_usd;
                } else {
                    totals.estimated_spend_usd += row.usage.cost_usd;
                    totals.estimated_requests += u64::from(!charge.unresolved || charge.partial);
                }
                totals.unresolved_requests += u64::from(charge.unresolved);
                totals.partial_requests += u64::from(charge.partial);
            })?;
        totals.rejected += rejected;
        if terminated {
            *slot = Some(Projection {
                start,
                as_of,
                revisions: active.values().map(|r| r.id.clone()).collect(),
                file: stamp,
                totals,
            });
        }
        Ok(totals)
    }
}
