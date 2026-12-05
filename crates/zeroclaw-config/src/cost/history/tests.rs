use super::*;
use crate::cost::{AttemptEvidence, TokenPresence, TokenUsage, UsageStatus};
use serde_json::json;
use std::fs::{self, OpenOptions};
use std::io::Write;

fn record(id: &str, conversation: Option<&str>) -> CostRecord {
    // Identical timestamps, agent and daemon for every chat. Only the stored
    // conversation ID establishes attribution; append position orders rows.
    let mut usage = TokenUsage::new("test-model", 2, 1, 0, 0.0, 0.0, 0.0);
    usage.timestamp = "2026-01-01T00:00:00Z".parse().unwrap();
    let mut row = CostRecord::with_agent("chat-a", Some("test-agent".into()), usage);
    row.id = id.into();
    row.conversation_id = conversation.map(str::to_owned);
    row
}

fn append(dir: &Path, rows: &[CostRecord]) {
    let path = super::super::tracker::ledger_path(dir);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    let mut file = OpenOptions::new()
        .append(true)
        .create(true)
        .open(path)
        .unwrap();
    for row in rows {
        serde_json::to_writer(&mut file, row).unwrap();
        file.write_all(b"\n").unwrap();
    }
}

fn page_for(
    dir: &Path,
    conversation: &str,
    limit: usize,
    cursor: Option<&str>,
) -> Result<RequestHistoryPage, HistoryError> {
    request_history(dir, conversation, conversation, limit, cursor)
}

fn ids(page: &RequestHistoryPage) -> Vec<&str> {
    page.requests.iter().map(|r| r.id.as_str()).collect()
}

#[test]
fn retries_followups_and_missing_evidence_round_trip() {
    let temp = tempfile::tempdir().unwrap();
    let mut first = record("first", Some("chat-a"));
    first.attempt = Some(AttemptEvidence {
        turn_id: Some("turn-a".into()),
        call_id: "call-a".into(),
        attempt_ordinal: 1,
        provider_ref: "provider-a".into(),
        accepted: false,
        usage_status: UsageStatus::Missing,
        cost_source: CostSource::Unknown,
        observed: TokenPresence {
            input: false,
            output: false,
            cached_input: false,
            cache_creation_input: false,
        },
    });
    first.usage.input_tokens = 0;
    first.usage.output_tokens = 0;
    let mut retry = first.clone();
    retry.id = "retry".into();
    retry.usage.cost_usd = 0.125;
    let attempt = retry.attempt.as_mut().unwrap();
    attempt.attempt_ordinal = 2;
    attempt.accepted = true;
    attempt.provider_ref = "provider-b".into();
    attempt.cost_source = CostSource::ProviderReported;
    let mut followup = first.clone();
    followup.id = "followup".into();
    followup.usage.input_tokens = 3;
    followup.usage.cost_usd = 0.00009;
    let attempt = followup.attempt.as_mut().unwrap();
    attempt.call_id = "call-b".into();
    attempt.accepted = true;
    attempt.observed.input = true;
    attempt.usage_status = UsageStatus::Partial;
    attempt.cost_source = CostSource::PartialEstimate;
    let mut free = followup.clone();
    free.id = "free".into();
    free.usage.input_tokens = 0;
    free.usage.cost_usd = 0.0;
    let attempt = free.attempt.as_mut().unwrap();
    attempt.turn_id = None;
    attempt.call_id = "call-c".into();
    attempt.observed.input = false;
    attempt.observed.output = true;
    attempt.cost_source = CostSource::Estimated;
    append(temp.path(), &[first, retry, followup, free]);

    let page = page_for(temp.path(), "chat-a", 50, None).unwrap();
    assert_eq!(ids(&page), ["free", "followup", "retry", "first"]);
    let wire = serde_json::to_value(page).unwrap();
    let items = wire["requests"].as_array().unwrap();
    assert_eq!(
        items[3],
        json!({
            "id":"first", "recorded_at":"2026-01-01T00:00:00Z", "turn_id":"turn-a",
            "call_id":"call-a", "attempt_index":0, "accepted":false,
            "provider_ref":"provider-a", "model":"test-model", "input_tokens":null,
            "output_tokens":null, "cost_usd":null, "cost_status":"unknown"
        })
    );
    assert_eq!(
        items[2],
        json!({
            "id":"retry", "recorded_at":"2026-01-01T00:00:00Z", "turn_id":"turn-a",
            "call_id":"call-a", "attempt_index":1, "accepted":true,
            "provider_ref":"provider-b", "model":"test-model", "input_tokens":null,
            "output_tokens":null, "cost_usd":0.125, "cost_status":"provider_reported"
        })
    );
    assert_eq!(items[1]["turn_id"], "turn-a");
    assert_eq!(items[1]["call_id"], "call-b");
    assert_eq!(items[1]["attempt_index"], 0);
    assert_eq!(items[1]["cost_status"], "partial");
    assert_eq!(items[1]["input_tokens"], 3);
    assert!(items[1]["output_tokens"].is_null());
    assert_eq!(items[1]["cost_usd"], 0.00009);
    assert_eq!(items[0]["cost_status"], "estimated");
    assert!(items[0]["input_tokens"].is_null());
    assert_eq!(items[0]["output_tokens"], 0);
    assert!(items[0]["turn_id"].is_null());
    assert_eq!(items[0]["cost_usd"], 0.0);
    assert_eq!(wire.get("next_cursor"), Some(&serde_json::Value::Null));
}

#[test]
fn conversation_pages_keep_the_initial_snapshot_during_appends() {
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path();
    append(
        dir,
        &[
            record("a1", Some("chat-a")),
            record("b1", Some("chat-b")),
            record("a2", Some("chat-a")),
            record("unattributed", None),
            record("a3", Some("chat-a")),
            record("b2", Some("chat-b")),
        ],
    );
    let first = page_for(dir, "chat-a", 2, None).unwrap();
    assert_eq!(ids(&first), ["a3", "a2"]);
    let cursor = first.next_cursor.as_deref();
    assert!(cursor.is_some());
    assert!(matches!(
        request_history(dir, "chat-a", "rpc_chat-a", 2, cursor),
        Err(HistoryError::InvalidCursor)
    ));
    let mut recent = record("a4", Some("chat-a"));
    recent.usage.timestamp = "2020-01-01T00:00:00Z".parse().unwrap();
    append(dir, &[recent, record("b3", Some("chat-b"))]);
    let second = page_for(dir, "chat-a", 2, cursor).unwrap();
    assert_eq!(ids(&second), ["a1"]);
    assert!(second.next_cursor.is_none());
    assert_eq!(ids(&page_for(dir, "chat-a", 1, cursor).unwrap()), ["a1"]);
    assert_eq!(
        ids(&page_for(dir, "chat-a", 10, None).unwrap()),
        ["a4", "a3", "a2", "a1"]
    );
    assert_eq!(
        ids(&page_for(dir, "chat-b", 10, None).unwrap()),
        ["b3", "b2", "b1"]
    );
    assert!(matches!(
        page_for(dir, "chat-b", 2, cursor),
        Err(HistoryError::InvalidCursor)
    ));
}

#[test]
fn attributed_legacy_rows_keep_only_their_recorded_evidence() {
    let temp = tempfile::tempdir().unwrap();
    let mut priced = record("priced", Some("chat-a"));
    priced.usage.cost_usd = 0.25;
    let mut ambiguous = record("zero", Some("chat-a"));
    ambiguous.usage.model.clear();
    append(temp.path(), &[priced, ambiguous]);
    let page = page_for(temp.path(), "chat-a", 50, None).unwrap();
    let wire = serde_json::to_value(page).unwrap();
    assert_eq!(
        wire["requests"][0],
        json!({
            "id":"zero", "recorded_at":"2026-01-01T00:00:00Z", "turn_id":null,
            "call_id":null, "attempt_index":null, "accepted":null,
            "provider_ref":null, "model":null, "input_tokens":2,
            "output_tokens":1, "cost_usd":null, "cost_status":"legacy"
        })
    );
    assert_eq!(wire["requests"][1]["cost_usd"], 0.25);
}

#[test]
fn reverse_blocks_recover_complete_records_and_resume_inside_concatenated_lines() {
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path();
    let mut large = record("a", Some("chat-a"));
    large.usage.model = "m".repeat(BLOCK_SIZE * 2);
    let mut large_other = record("other", Some("chat-b"));
    large_other.usage.model = "x".repeat(BLOCK_SIZE);
    append(dir, &[record("oldest", Some("chat-a")), large_other]);
    let mut file = OpenOptions::new()
        .append(true)
        .open(super::super::tracker::ledger_path(dir))
        .unwrap();
    for row in [
        large,
        record("b", Some("chat-a")),
        record("c", Some("chat-a")),
    ] {
        serde_json::to_writer(&mut file, &row).unwrap();
    }
    file.write_all(b"{torn\nmalformed\n\n").unwrap();
    append(dir, &[record("newest", Some("chat-a"))]);
    let mut cursor = None;
    for id in ["newest", "c", "b", "a", "oldest"] {
        let page = page_for(dir, "chat-a", 1, cursor.as_deref()).unwrap();
        assert_eq!(ids(&page), [id]);
        cursor = page.next_cursor;
        assert_eq!(cursor.is_none(), id == "oldest");
    }
}

#[test]
fn absent_storage_bounds_and_invalid_or_stale_cursors() {
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path();
    let page = page_for(dir, "chat-a", 1, None).unwrap();
    assert!(page.requests.is_empty());
    assert!(page.next_cursor.is_none());
    assert!(!dir.join("state").exists());
    for limit in [0, MAX_PAGE_SIZE + 1] {
        assert!(matches!(
            page_for(dir, "chat-a", limit, None),
            Err(HistoryError::InvalidLimit)
        ));
    }
    for bad in ["h1.123".to_owned(), "h1.".to_owned() + &"ff".repeat(900)] {
        assert!(matches!(
            page_for(dir, "chat-a", 1, Some(&bad)),
            Err(HistoryError::InvalidCursor)
        ));
    }
    let rows = [record("a", Some("chat-a")), record("b", Some("chat-a"))];
    append(dir, &rows);
    let cursor = page_for(dir, "chat-a", 1, None)
        .unwrap()
        .next_cursor
        .unwrap();
    let tampered = format!(
        "{}{}",
        &cursor[..cursor.len() - 1],
        if cursor.ends_with('a') { "b" } else { "a" }
    );
    assert!(matches!(
        page_for(dir, "chat-a", 1, Some(&tampered)),
        Err(HistoryError::InvalidCursor)
    ));
    let path = super::super::tracker::ledger_path(dir);
    fs::rename(&path, path.with_extension("old")).unwrap();
    assert!(matches!(
        page_for(dir, "chat-a", 1, Some(&cursor)),
        Err(HistoryError::StaleCursor)
    ));
    append(
        dir,
        &[record("x", Some("chat-a")), record("y", Some("chat-a"))],
    );
    assert!(matches!(
        page_for(dir, "chat-a", 1, Some(&cursor)),
        Err(HistoryError::StaleCursor)
    ));
    let cursor = page_for(dir, "chat-a", 1, None)
        .unwrap()
        .next_cursor
        .unwrap();
    std::fs::write(path, []).unwrap();
    assert!(matches!(
        page_for(dir, "chat-a", 1, Some(&cursor)),
        Err(HistoryError::StaleCursor)
    ));
}
