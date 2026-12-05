//! Read-only, conversation-scoped pages of the append-only cost ledger.

use super::{CostRecord, CostSource};
use chacha20poly1305::aead::{Aead, Generate, KeyInit, Payload};
use chacha20poly1305::{ChaCha20Poly1305, Nonce};
use serde::Serialize;
use sha2::{Digest, Sha256};
use std::collections::VecDeque;
use std::fs::File;
use std::io::{self, BufReader, Read, Seek, SeekFrom};
use std::path::Path;
use std::sync::LazyLock;

pub const DEFAULT_PAGE_SIZE: usize = 50;
pub const MAX_PAGE_SIZE: usize = 200;
const BLOCK_SIZE: usize = 64 * 1024;

#[derive(Debug, Serialize)]
#[cfg_attr(feature = "schema-export", derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum RequestCostStatus {
    ProviderReported,
    Estimated,
    Partial,
    Unknown,
    Legacy,
}

#[derive(Debug, Serialize)]
#[cfg_attr(feature = "schema-export", derive(schemars::JsonSchema))]
pub struct RequestHistoryItem {
    pub id: String,
    /// The ledger's recorded UTC time, in RFC 3339.
    pub recorded_at: String,
    pub turn_id: Option<String>,
    pub call_id: Option<String>,
    /// Zero-based within this logical model call.
    pub attempt_index: Option<u32>,
    pub accepted: Option<bool>,
    pub provider_ref: Option<String>,
    pub model: Option<String>,
    pub input_tokens: Option<u64>,
    pub output_tokens: Option<u64>,
    pub cost_usd: Option<f64>,
    pub cost_status: RequestCostStatus,
}

impl From<CostRecord> for RequestHistoryItem {
    fn from(record: CostRecord) -> Self {
        let tokens = record.observed_tokens();
        let cost_usd = record.known_cost_usd();
        let cost_status = match record.cost_source() {
            CostSource::ProviderReported => RequestCostStatus::ProviderReported,
            CostSource::Estimated => RequestCostStatus::Estimated,
            CostSource::PartialEstimate => RequestCostStatus::Partial,
            CostSource::Unknown => RequestCostStatus::Unknown,
            CostSource::Legacy => RequestCostStatus::Legacy,
        };
        let attempt = record.attempt;
        Self {
            id: record.id,
            recorded_at: record
                .usage
                .timestamp
                .to_rfc3339_opts(chrono::SecondsFormat::AutoSi, true),
            turn_id: attempt.as_ref().and_then(|a| a.turn_id.clone()),
            call_id: attempt.as_ref().map(|a| a.call_id.clone()),
            attempt_index: attempt
                .as_ref()
                .and_then(|a| a.attempt_ordinal.checked_sub(1)),
            accepted: attempt.as_ref().map(|a| a.accepted),
            provider_ref: attempt.map(|a| a.provider_ref),
            model: (!record.usage.model.is_empty()).then_some(record.usage.model),
            input_tokens: tokens.input_tokens,
            output_tokens: tokens.output_tokens,
            cost_usd,
            cost_status,
        }
    }
}

#[derive(Debug, Default, Serialize)]
#[cfg_attr(feature = "schema-export", derive(schemars::JsonSchema))]
pub struct RequestHistoryPage {
    pub requests: Vec<RequestHistoryItem>,
    /// Continue with this opaque cursor. Null marks the end of this snapshot.
    pub next_cursor: Option<String>,
}

#[derive(Debug, thiserror::Error)]
pub enum HistoryError {
    #[error("limit must be between 1 and {MAX_PAGE_SIZE}")]
    InvalidLimit,
    #[error("invalid request history cursor")]
    InvalidCursor,
    #[error("request history snapshot changed; start a fresh request")]
    StaleCursor,
    #[error("request history could not be read")]
    Storage(#[from] io::Error),
}

// Both the seek position and snapshot length concern a shared file. Keep them
// private to the reader and authenticate the conversation as associated data.
static CURSOR_CIPHER: LazyLock<ChaCha20Poly1305> =
    LazyLock::new(|| ChaCha20Poly1305::new(&rand::random::<[u8; 32]>().into()));

struct Cursor {
    before: u64,
    snapshot_end: u64,
    anchor: [u8; 32],
}

impl Cursor {
    fn encode(&self, scope: &[u8]) -> Result<String, HistoryError> {
        let nonce = Nonce::generate();
        let mut bytes = Vec::with_capacity(48);
        bytes.extend_from_slice(&self.before.to_le_bytes());
        bytes.extend_from_slice(&self.snapshot_end.to_le_bytes());
        bytes.extend_from_slice(&self.anchor);
        let cipher = CURSOR_CIPHER
            .encrypt(
                &nonce,
                Payload {
                    msg: &bytes,
                    aad: scope,
                },
            )
            .map_err(|_| io::Error::other("could not seal history cursor"))?;
        Ok(format!("h1.{}{}", hex::encode(nonce), hex::encode(cipher)))
    }

    fn decode(value: &str, scope: &[u8]) -> Result<Self, HistoryError> {
        let hex = value
            .strip_prefix("h1.")
            // Hex-encoded nonce, fixed-width body and authentication tag.
            .filter(|s| s.len() == 2 * (12 + 48 + 16))
            .ok_or(HistoryError::InvalidCursor)?;
        let bytes = hex::decode(hex).map_err(|_| HistoryError::InvalidCursor)?;
        let (nonce, encrypted) = bytes
            .split_at_checked(12)
            .ok_or(HistoryError::InvalidCursor)?;
        let nonce = Nonce::try_from(nonce).map_err(|_| HistoryError::InvalidCursor)?;
        let plain = CURSOR_CIPHER
            .decrypt(
                &nonce,
                Payload {
                    msg: encrypted,
                    aad: scope,
                },
            )
            .map_err(|_| HistoryError::InvalidCursor)?;
        let mut before = [0; 8];
        let mut end = [0; 8];
        let mut anchor = [0; 32];
        let mut plain = plain.as_slice();
        for field in [&mut before[..], &mut end, &mut anchor] {
            plain
                .read_exact(field)
                .map_err(|_| HistoryError::InvalidCursor)?;
        }
        Ok(Self {
            before: u64::from_le_bytes(before),
            snapshot_end: u64::from_le_bytes(end),
            anchor,
        })
    }
}

// Timestamps change on append. Bind to the open file and bytes at the original
// boundary instead, so apps can paginate while new records arrive.
fn snapshot_anchor(file: &mut File, end: u64) -> io::Result<[u8; 32]> {
    let mut hash = Sha256::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let meta = file.metadata()?;
        hash.update(meta.dev().to_le_bytes());
        hash.update(meta.ino().to_le_bytes());
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        hash.update(file.metadata()?.creation_time().to_le_bytes());
    }
    let mut sample = [0u8; 128];
    let size = end.min(sample.len() as u64) as usize;
    for offset in [0, end - size as u64] {
        file.seek(SeekFrom::Start(offset))?;
        file.read_exact(&mut sample[..size])?;
        hash.update(&sample[..size]);
    }
    Ok(hash.finalize().into())
}

/// Opens the existing ledger read-only, including when tracking is disabled.
/// The caller supplies the record's conversation ID and the canonical session
/// key that it authorized. RPC and gateway conversations can have distinct
/// storage keys even when their accounting IDs are spelled identically.
/// New appends never move an already issued cursor. A sparse chat may require
/// scanning unrelated rows; each continuation seeks past the rows already read.
pub fn request_history(
    data_dir: &Path,
    conversation: &str,
    authorized_session_key: &str,
    limit: usize,
    cursor: Option<&str>,
) -> Result<RequestHistoryPage, HistoryError> {
    if !(1..=MAX_PAGE_SIZE).contains(&limit) {
        return Err(HistoryError::InvalidLimit);
    }
    let path = super::tracker::ledger_path(data_dir);
    let scope = Sha256::new()
        .chain_update(path.as_os_str().as_encoded_bytes())
        .chain_update([0])
        .chain_update(authorized_session_key.as_bytes())
        .finalize();
    let cursor = cursor.map(|c| Cursor::decode(c, &scope)).transpose()?;
    let mut file = match File::open(&path) {
        Ok(file) => file,
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            return if cursor.is_some() {
                Err(HistoryError::StaleCursor)
            } else {
                Ok(RequestHistoryPage::default())
            };
        }
        Err(e) => return Err(e.into()),
    };
    let size = file.metadata()?.len();
    let snapshot_end = cursor.as_ref().map_or(size, |c| c.snapshot_end);
    if size < snapshot_end {
        return Err(HistoryError::StaleCursor);
    }
    let anchor = snapshot_anchor(&mut file, snapshot_end)?;
    if cursor.as_ref().is_some_and(|c| c.anchor != anchor) {
        return Err(HistoryError::StaleCursor);
    }
    let before = cursor.map_or(snapshot_end, |c| c.before);
    let mut items = older_rows(&mut file, before, conversation, limit + 1)?;
    let next_cursor = if items.len() > limit {
        items.pop();
        Some(
            Cursor {
                before: items[limit - 1].0,
                snapshot_end,
                anchor,
            }
            .encode(&scope)?,
        )
    } else {
        None
    };
    Ok(RequestHistoryPage {
        requests: items.into_iter().map(|(_, row)| row.into()).collect(),
        next_cursor,
    })
}

// Visit physical lines from newest to oldest. Ordinary rows decode directly
// from the fixed block. A line spanning blocks streams from disk, including
// old concatenated JSON objects and complete prefixes preceding torn bytes.
fn older_rows(
    file: &mut File,
    before: u64,
    conversation: &str,
    wanted: usize,
) -> io::Result<Vec<(u64, CostRecord)>> {
    let mut items = Vec::with_capacity(wanted);
    let mut block = vec![0; BLOCK_SIZE];
    let mut block_end = before;
    let mut line_end = before;
    while block_end > 0 {
        let block_start = block_end.saturating_sub(BLOCK_SIZE as u64);
        let bytes = &mut block[..(block_end - block_start) as usize];
        file.seek(SeekFrom::Start(block_start))?;
        file.read_exact(bytes)?;
        let starts = bytes
            .iter()
            .enumerate()
            .rev()
            .filter(|(_, b)| **b == b'\n')
            .map(|(i, _)| block_start + i as u64 + 1)
            .chain((block_start == 0).then_some(0));
        for start in starts {
            if start < line_end {
                if line_end <= block_end {
                    let slice =
                        &bytes[(start - block_start) as usize..(line_end - block_start) as usize];
                    let stream = serde_json::Deserializer::from_slice(slice).into_iter();
                    collect_line(stream, start, conversation, wanted, &mut items)?;
                } else {
                    file.seek(SeekFrom::Start(start))?;
                    let reader = BufReader::new(file.take(line_end - start));
                    let stream = serde_json::Deserializer::from_reader(reader).into_iter();
                    collect_line(stream, start, conversation, wanted, &mut items)?;
                }
                if items.len() == wanted {
                    return Ok(items);
                }
            }
            line_end = start.saturating_sub(1);
        }
        block_end = block_start;
    }
    Ok(items)
}

fn collect_line<'de, R: serde_json::de::Read<'de>>(
    mut stream: serde_json::StreamDeserializer<'de, R, CostRecord>,
    start: u64,
    conversation: &str,
    wanted: usize,
    items: &mut Vec<(u64, CostRecord)>,
) -> io::Result<()> {
    let remaining = wanted - items.len();
    let mut matches = VecDeque::new();
    let mut offset = start;
    while let Some(record) = stream.next() {
        match record {
            Ok(row) if row.conversation_id.as_deref() == Some(conversation) => {
                if matches.len() == remaining {
                    matches.pop_front();
                }
                matches.push_back((offset, row));
            }
            Ok(_) => {}
            Err(e) if e.is_io() => return Err(e.into()),
            Err(_) => break, // Same complete-prefix recovery as the aggregate reader.
        }
        offset = start + stream.byte_offset() as u64;
    }
    items.extend(matches.into_iter().rev());
    Ok(())
}

#[cfg(test)]
mod tests;
