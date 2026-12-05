//! Exercise the production reliable dispatch and compatible HTTP adapter.
//! All responses are synthetic. The server has no external transport.
use super::*;
use crate::dispatch::{AccountedCallReport, AccountedChatScope, ProviderDispatch};
use crate::reliable::ReliableModelProvider;
use crate::traits::{ChatMessage, ChatRequest, ModelProvider, StreamOptions};
use axum::{
    Json, Router,
    http::StatusCode,
    response::{IntoResponse, Redirect},
    routing::post,
};
use futures_util::StreamExt;
use serde_json::{Value, json};
use std::sync::atomic::{AtomicUsize, Ordering};
use tempfile::TempDir;
use tokio::sync::Notify;
use zeroclaw_api::turn_stop::turn_stop;
use zeroclaw_config::cost::{BudgetPeriod, TokenUsage};
use zeroclaw_config::schema::CostConfig;

const PRIMARY: &str = "custom.primary";
const SECONDARY: &str = "custom.secondary";
const MODEL: &str = "fixture-model";

struct Endpoint {
    url: String,
    posts: Arc<AtomicUsize>,
    received: Arc<Notify>,
    release: Arc<Notify>,
    server: tokio::task::JoinHandle<()>,
}

enum Reply {
    Text,
    Pending,
    Unavailable,
    Redirect(String),
    RejectReasoning,
    ChargeOnly(f64),
}

impl Endpoint {
    async fn new(reply: Reply) -> Self {
        let posts = Arc::new(AtomicUsize::new(0));
        let received = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());
        let reply = Arc::new(reply);
        let handler = {
            let posts = posts.clone();
            let received = received.clone();
            let release = release.clone();
            move |Json(request): Json<Value>| {
                let received = received.clone();
                let release = release.clone();
                let reply = reply.clone();
                posts.fetch_add(1, Ordering::SeqCst);
                async move {
                    assert_eq!(request["model"], MODEL);
                    received.notify_one();
                    match &*reply {
                        Reply::Pending => release.notified().await,
                        Reply::Unavailable => {
                            return (
                                StatusCode::SERVICE_UNAVAILABLE,
                                Json(json!({"error": "fixture"})),
                            )
                                .into_response();
                        }
                        Reply::Redirect(target) => {
                            return Redirect::temporary(target).into_response();
                        }
                        Reply::RejectReasoning
                            if request.get("tools").is_some()
                                && request["reasoning_effort"] != "none" =>
                        {
                            let error = json!({"error": {
                                "message": "Function tools with reasoning effort are not supported",
                                "param": "reasoning_effort"
                            }});
                            return (StatusCode::BAD_REQUEST, Json(error)).into_response();
                        }
                        Reply::ChargeOnly(usd) => {
                            return Json(json!({
                                "choices": [{"message": {"role": "assistant", "content": "billed"}, "finish_reason": "stop"}],
                                "usage": {"cost": usd}
                            })).into_response();
                        }
                        Reply::Text | Reply::RejectReasoning => {}
                    }
                    (StatusCode::OK, Json(json!({
                        "choices":[{"message":{"role":"assistant","content":"recorded response"},"finish_reason":"stop"}],
                        "usage":{"prompt_tokens":3,"completion_tokens":2}
                    }))).into_response()
                }
            }
        };
        let app = Router::new().route("/chat/completions", post(handler));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let server = ::zeroclaw_spawn::spawn!(async move {
            axum::serve(listener, app).await.unwrap();
        });
        Self {
            url,
            posts,
            received,
            release,
            server,
        }
    }

    fn provider(&self, alias: &str) -> Box<dyn ModelProvider> {
        crate::factory::dispatch_family_factory(
            None,
            "custom",
            alias,
            Some("fixture-credential"),
            Some(&self.url),
            &crate::ModelProviderRuntimeOptions {
                native_tools: Some(true),
                ..Default::default()
            },
        )
        .unwrap()
    }

    fn count(&self) -> usize {
        self.posts.load(Ordering::SeqCst)
    }
}

impl Drop for Endpoint {
    fn drop(&mut self) {
        self.server.abort();
    }
}

fn config(mode: &str, maximum: Option<f64>) -> CostConfig {
    let mut config = CostConfig {
        daily_limit_usd: 1.0,
        monthly_limit_usd: 10.0,
        ..CostConfig::default()
    };
    config.enforcement.mode = mode.into();
    if let Some(maximum) = maximum {
        for profile in [PRIMARY, SECONDARY] {
            config
                .enforcement
                .request_max_usd
                .insert(format!("{profile}/{MODEL}"), maximum);
        }
    }
    config
}

fn tracking_context(config: CostConfig, directory: &TempDir) -> ToolLoopCostTrackingContext {
    ToolLoopCostTrackingContext::new(
        Arc::new(CostTracker::new(config, directory.path()).unwrap()),
        Arc::default(),
    )
}

fn dispatch(primary: &Endpoint, secondary: Option<&Endpoint>, retries: u32) -> ProviderDispatch {
    let mut providers = vec![(PRIMARY.to_string(), primary.provider("primary"))];
    if let Some(endpoint) = secondary {
        providers.push((SECONDARY.to_string(), endpoint.provider("secondary")));
    }
    ProviderDispatch::new(Arc::new(ReliableModelProvider::new(
        "routing", providers, retries, 0,
    )))
}

async fn chat(
    context: &ToolLoopCostTrackingContext,
    dispatch: &ProviderDispatch,
) -> (
    anyhow::Result<crate::traits::ChatResponse>,
    AccountedCallReport,
) {
    let scope = AccountedChatScope::new();
    let messages = [ChatMessage::user("synthetic budget fixture")];
    let result = TOOL_LOOP_COST_TRACKING_CONTEXT
        .scope(
            Some(context.clone()),
            scope.scope(dispatch.chat(ChatRequest::new(&messages), MODEL, None)),
        )
        .await;
    if result.is_ok() {
        scope.mark_logical_success();
    }
    (result, scope.take())
}

fn is_pause(error: &anyhow::Error) -> bool {
    turn_stop(error).is_some_and(|stop| stop.code == TurnStopCode::BudgetExhausted)
}

fn settle(tracker: &CostTracker, report: &AccountedCallReport, chat_id: &str) {
    let accepted_id = report
        .accepted_route()
        .and_then(|_| report.attempts().last())
        .map(|a| a.id);
    for attempt in report.attempts().iter().cloned() {
        let id = attempt.id;
        let (usage, evidence) =
            attempt.into_ledger_usage(None, Some(id) == accepted_id, |_, _, _| None);
        tracker
            .record_attempt_usage(
                usage,
                None,
                None,
                Some(chat_id.into()),
                (id, evidence),
                None,
            )
            .unwrap();
    }
}

fn rows(directory: &TempDir) -> Vec<zeroclaw_config::cost::CostRecord> {
    std::fs::read_to_string(directory.path().join("state/costs.jsonl"))
        .unwrap()
        .lines()
        .map(|row| serde_json::from_str(row).unwrap())
        .collect()
}

async fn noticed_chat(
    context: &ToolLoopCostTrackingContext,
    dispatcher: &ProviderDispatch,
) -> (
    anyhow::Result<crate::traits::ChatResponse>,
    AccountedCallReport,
    Option<BudgetRisk>,
) {
    let (send, mut receive) = tokio::sync::mpsc::channel(4);
    let (response, report) = BUDGET_NOTICE_SINK
        .scope(Some(BudgetNoticeSink::new(send)), chat(context, dispatcher))
        .await;
    let reason = receive.try_recv().ok().map(|event| match event {
        TurnEvent::BudgetRisk { reason } => reason,
        other => panic!("unexpected budget notice {other:?}"),
    });
    assert!(receive.try_recv().is_err());
    (response, report, reason)
}

#[tokio::test]
async fn advisory_warns_once_and_allows_unbounded_fallback() {
    let first = Endpoint::new(Reply::Unavailable).await;
    let second = Endpoint::new(Reply::Text).await;
    let tmp = TempDir::new().unwrap();
    let context = tracking_context(config("warn", None), &tmp);
    let dispatch = dispatch(&first, Some(&second), 0);
    let (result, report, reason) = noticed_chat(&context, &dispatch).await;
    assert!(result.is_ok(), "{result:?}");
    assert_eq!(
        (first.count(), second.count(), report.attempts().len()),
        (1, 1, 2)
    );
    assert_eq!(reason, Some(BudgetRisk::UnknownRequestCost));
    settle(context.tracker.as_deref().unwrap(), &report, "fallback");
    let receipts = rows(&tmp);
    assert_ne!(receipts[0].id, receipts[1].id);
    let rejected = receipts[0].attempt.as_ref().unwrap();
    let accepted = receipts[1].attempt.as_ref().unwrap();
    assert_eq!(rejected.call_id, accepted.call_id);
    assert_eq!((rejected.attempt_ordinal, accepted.attempt_ordinal), (1, 2));
    assert_eq!(
        (
            rejected.provider_ref.as_str(),
            accepted.provider_ref.as_str()
        ),
        (PRIMARY, SECONDARY)
    );
    assert!(!rejected.accepted);
    assert!(accepted.accepted);
}

#[tokio::test]
async fn strict_bounded_paid_route_reserves_before_overlapping_send() {
    let server = Endpoint::new(Reply::Pending).await;
    let tmp = TempDir::new().unwrap();
    let context = tracking_context(config("pause_on_risk", Some(0.6)), &tmp);
    let dispatch = dispatch(&server, None, 2);
    let first = noticed_chat(&context, &dispatch);
    let overlap = async {
        tokio::time::timeout(
            std::time::Duration::from_secs(5),
            server.received.notified(),
        )
        .await
        .expect("first POST reaches the fixture");
        let tracker = context.tracker.as_ref().unwrap();
        assert_eq!(
            tracker
                .budget_balance(BudgetPeriod::Day)
                .unwrap()
                .effective_spend_usd,
            0.0
        );
        let (result, report, reason) = noticed_chat(&context, &dispatch).await;
        assert!(is_pause(&result.unwrap_err()));
        assert_eq!(reason, Some(BudgetRisk::ProjectedLimit));
        assert!(report.attempts().is_empty());
        settle(tracker, &report, "chat-two");
        assert_eq!(server.count(), 1);
        server.release.notify_one();
    };
    let ((result, report, reason), ()) = tokio::join!(first, overlap);
    assert!(result.is_ok(), "{result:?}");
    assert_eq!(reason, None);
    assert_eq!(report.attempts().len(), 1);
    let attempt = &report.attempts()[0];
    assert_eq!(attempt.provider_ref(), PRIMARY);
    let tracker = context.tracker.as_ref().unwrap();
    settle(tracker, &report, "chat-one");
    let receipts = rows(&tmp);
    assert_eq!(receipts.len(), 1);
    assert_eq!(receipts[0].conversation_id.as_deref(), Some("chat-one"));
    assert_eq!(receipts[0].id, attempt.id.to_string());
    assert!(receipts[0].attempt.as_ref().unwrap().accepted);
    // The response gave counts without a charge or rate. Its spent amount
    // stays unavailable after the hold retires, including after a restart.
    let restarted = tracking_context(config("pause_on_risk", Some(0.6)), &tmp);
    let (result, report) = chat(&restarted, &dispatch).await;
    assert!(is_pause(&result.unwrap_err()));
    assert!(report.attempts().is_empty());
    assert_eq!(server.count(), 1);
}

#[tokio::test]
async fn strict_denies_a_retry_before_it_or_a_fallback_can_send() {
    let first = Endpoint::new(Reply::Unavailable).await;
    let second = Endpoint::new(Reply::Text).await;
    let tmp = TempDir::new().unwrap();
    let context = tracking_context(config("pause_on_risk", Some(0.6)), &tmp);
    let dispatch = dispatch(&first, Some(&second), 2);
    let (result, report) = chat(&context, &dispatch).await;
    assert!(is_pause(&result.unwrap_err()));
    assert_eq!(
        (first.count(), second.count(), report.attempts().len()),
        (1, 0, 1)
    );
}

#[tokio::test]
async fn strict_checks_stream_before_first_post_and_does_not_bill_denial() {
    let server = Endpoint::new(Reply::Text).await;
    let tmp = TempDir::new().unwrap();
    let context = tracking_context(config("pause_on_risk", None), &tmp);
    let dispatch = dispatch(&server, None, 0);
    let scope = AccountedChatScope::new();
    let messages = [ChatMessage::user("synthetic")];
    TOOL_LOOP_COST_TRACKING_CONTEXT
        .scope(
            Some(context),
            scope.scope(async {
                let mut events = dispatch.stream_chat(
                    ChatRequest::new(&messages),
                    MODEL,
                    None,
                    StreamOptions::new(true),
                );
                assert!(matches!(
                    events.next().await,
                    Some(Err(crate::traits::StreamError::Terminal(_)))
                ));
            }),
        )
        .await;
    assert_eq!(server.count(), 0);
    assert!(scope.take().attempts().is_empty());
}

#[tokio::test]
async fn block_allows_unbounded_paid_request_until_known_depletion() {
    let server = Endpoint::new(Reply::Text).await;
    let tmp = TempDir::new().unwrap();
    let context = tracking_context(config("block", None), &tmp);
    let dispatch = dispatch(&server, None, 0);
    assert!(chat(&context, &dispatch).await.0.is_ok());
    let tracker = context.tracker.as_ref().unwrap();
    tracker
        .record_usage(TokenUsage::new(MODEL, 1_000_000, 0, 0, 1.0, 0.0, 0.0))
        .unwrap();
    let (result, report) = chat(&context, &dispatch).await;
    assert!(is_pause(&result.unwrap_err()));
    assert!(report.attempts().is_empty());
    assert_eq!(server.count(), 1);
}

#[tokio::test]
async fn a_verified_cap_rejects_redirected_generation_posts() {
    let destination = Endpoint::new(Reply::Text).await;
    let redirect = Endpoint::new(Reply::Redirect(format!(
        "{}/chat/completions",
        destination.url
    )))
    .await;
    let tmp = TempDir::new().unwrap();
    let context = tracking_context(config("pause_on_risk", Some(0.6)), &tmp);
    let dispatch = dispatch(&redirect, None, 0);
    let (result, report) = chat(&context, &dispatch).await;
    assert!(result.is_err());
    assert_eq!(
        (
            redirect.count(),
            destination.count(),
            report.attempts().len()
        ),
        (1, 0, 1)
    );
}

#[tokio::test]
async fn an_uncapped_advisory_reports_one_adapter_attempt_across_a_transport_redirect() {
    let destination = Endpoint::new(Reply::Text).await;
    let redirect = Endpoint::new(Reply::Redirect(format!(
        "{}/chat/completions",
        destination.url
    )))
    .await;
    let directory = TempDir::new().unwrap();
    let context = tracking_context(config("warn", None), &directory);
    let (result, report, reason) = noticed_chat(&context, &dispatch(&redirect, None, 0)).await;
    assert!(result.is_ok());
    assert_eq!(reason, Some(BudgetRisk::UnknownRequestCost));
    assert_eq!(
        (
            redirect.count(),
            destination.count(),
            report.attempts().len()
        ),
        (1, 1, 1)
    );
    // The destination's 3 input and 2 output tokens price to $0.50. The
    // intermediate endpoint supplied no local charge evidence.
    let attempt = report.attempts()[0].clone();
    let id = attempt.id;
    let (usage, evidence) = attempt.into_ledger_usage(None, true, |_, model, counts| {
        Some(TokenUsage::new(
            model,
            counts.input_tokens.unwrap(),
            counts.output_tokens.unwrap(),
            0,
            125_000.0,
            62_500.0,
            0.0,
        ))
    });
    assert_eq!(usage.cost_usd, 0.50);
    let tracker = context.tracker.as_deref().unwrap();
    tracker
        .record_attempt_usage(
            usage,
            None,
            None,
            Some("redirect".into()),
            (id, evidence),
            None,
        )
        .unwrap();
    let balance = tracker.budget_balance(BudgetPeriod::Day).unwrap();
    assert_eq!(balance.effective_spend_usd, 0.50);
    assert_eq!(balance.unresolved_requests, 1);
    assert!(!balance.pricing_complete);
    let receipt = rows(&directory);
    assert_eq!(receipt.len(), 1);
    assert_eq!(
        receipt[0].cost_source(),
        zeroclaw_config::cost::CostSource::PartialEstimate
    );
    let item = zeroclaw_config::cost::history::RequestHistoryItem::from(
        receipt.into_iter().next().unwrap(),
    );
    assert!(matches!(
        item.cost_status,
        zeroclaw_config::cost::history::RequestCostStatus::Partial
    ));
    assert_eq!(
        (
            item.accepted,
            item.input_tokens,
            item.output_tokens,
            item.cost_usd
        ),
        (Some(true), Some(3), Some(2), Some(0.50))
    );
}

#[tokio::test]
async fn compatible_schema_retry_settles_each_sent_post_once() {
    for (maximum, allowed_posts) in [(0.4, 2), (0.6, 1)] {
        let server = Endpoint::new(Reply::RejectReasoning).await;
        let tmp = TempDir::new().unwrap();
        let context = tracking_context(config("pause_on_risk", Some(maximum)), &tmp);
        let dispatch = dispatch(&server, None, 0);
        let scope = AccountedChatScope::new();
        let messages = [ChatMessage::user("synthetic tools request")];
        let tools = [zeroclaw_api::tool::ToolSpec::new(
            "fixture_tool",
            "Synthetic tool",
            json!({"type":"object"}),
        )];
        let result = TOOL_LOOP_COST_TRACKING_CONTEXT
            .scope(
                Some(context.clone()),
                scope.scope(dispatch.chat(
                    ChatRequest::new(&messages).with_tools(&tools),
                    MODEL,
                    None,
                )),
            )
            .await;
        if allowed_posts == 2 {
            assert!(result.is_ok(), "{result:?}");
            scope.mark_logical_success();
        } else {
            assert!(is_pause(&result.unwrap_err()));
        }
        let report = scope.take();
        assert_eq!(server.count(), allowed_posts);
        assert_eq!(report.attempts().len(), allowed_posts);
        let tracker = context.tracker.as_ref().unwrap();
        for (idx, attempt) in report.attempts().iter().cloned().enumerate() {
            assert_eq!(attempt.provider_ref(), PRIMARY);
            assert_eq!(attempt.model(), MODEL);
            assert_eq!(attempt.attempt_ordinal, idx as u32 + 1);
            let id = attempt.id;
            let (usage, evidence) =
                attempt.into_ledger_usage(None, allowed_posts == 2 && idx == 1, |_, _, _| None);
            tracker
                .record_attempt_usage(usage, None, None, None, (id, evidence), None)
                .unwrap();
        }
        let rows = rows(&tmp);
        assert_eq!(rows.len(), allowed_posts);
        assert!(!rows[0].attempt.as_ref().unwrap().accepted);
        assert_eq!(rows[0].known_cost_usd(), None);
        if allowed_posts == 2 {
            assert_ne!(rows[0].id, rows[1].id);
            assert!(rows[1].attempt.as_ref().unwrap().accepted);
            assert_eq!(rows[1].observed_tokens().input_tokens, Some(3));
        }
    }
}

#[tokio::test]
async fn advisory_overlapping_chats_have_distinct_receipts_and_warn_the_second_chat() {
    let first = Endpoint::new(Reply::Pending).await;
    let second = Endpoint::new(Reply::Text).await;
    let directory = TempDir::new().unwrap();
    let context = tracking_context(config("warn", Some(0.60)), &directory);
    let tracker = context.tracker.as_deref().unwrap();
    let first_dispatch = dispatch(&first, None, 0);
    let second_dispatch = dispatch(&second, None, 0);
    let overlap = async {
        tokio::time::timeout(std::time::Duration::from_secs(5), first.received.notified())
            .await
            .unwrap();
        assert_eq!(
            tracker
                .budget_balance(BudgetPeriod::Day)
                .unwrap()
                .effective_spend_usd,
            0.0
        );
        let (response, report, reason) = noticed_chat(&context, &second_dispatch).await;
        assert!(response.is_ok());
        assert_eq!(reason, Some(BudgetRisk::ProjectedLimit));
        assert_eq!(report.attempts().len(), 1);
        settle(tracker, &report, "chat-two");
        first.release.notify_one();
    };
    let ((response, report, reason), ()) =
        tokio::join!(noticed_chat(&context, &first_dispatch), overlap);
    assert!(response.is_ok());
    assert_eq!(reason, None);
    assert_eq!(report.attempts().len(), 1);
    settle(tracker, &report, "chat-one");
    let rows = rows(&directory);
    assert_eq!((first.count(), second.count(), rows.len()), (1, 1, 2));
    assert_eq!(rows[0].conversation_id.as_deref(), Some("chat-two"));
    assert_eq!(rows[1].conversation_id.as_deref(), Some("chat-one"));
    assert_ne!(rows[0].id, rows[1].id);
    assert_ne!(
        rows[0].attempt.as_ref().unwrap().call_id,
        rows[1].attempt.as_ref().unwrap().call_id
    );
    assert!(rows.iter().all(|row| row.known_cost_usd().is_none()));
}

#[tokio::test]
async fn a_reported_fixed_charge_warns_without_tokens_and_cannot_bound_the_next_request() {
    const PROFILE: &str = "openrouter.fixture";
    let endpoint = Endpoint::new(Reply::ChargeOnly(0.80)).await;
    let provider = crate::openrouter::OpenRouterModelProvider::builder("fixture")
        .credential(Some("synthetic"))
        .test_base_url(&endpoint.url)
        .build();
    let dispatcher = ProviderDispatch::new(Arc::new(ReliableModelProvider::new(
        "routing",
        vec![(PROFILE.into(), Box::new(provider))],
        0,
        0,
    )));
    let directory = TempDir::new().unwrap();
    let context = tracking_context(config("warn", None), &directory);
    let tracker = context.tracker.as_deref().unwrap();
    let (response, report, reason) = noticed_chat(&context, &dispatcher).await;
    assert!(response.is_ok(), "{response:?}");
    assert_eq!(reason, Some(BudgetRisk::UnknownRequestCost));
    settle(tracker, &report, "fixed");
    let receipt = rows(&directory);
    assert_eq!(receipt.len(), 1);
    assert_eq!(receipt[0].known_cost_usd(), Some(0.80));
    assert_eq!(receipt[0].observed_tokens().input_tokens, None);
    let balance = tracker.budget_balance(BudgetPeriod::Day).unwrap();
    assert_eq!(balance.reported_request_usd, 0.80);
    assert_eq!(balance.unresolved_requests, 0);
    tracker.update_config(config("pause_on_risk", None));
    let (response, denied, reason) = noticed_chat(&context, &dispatcher).await;
    assert!(is_pause(&response.unwrap_err()));
    assert!(denied.attempts().is_empty());
    assert_eq!(reason, Some(BudgetRisk::UnknownRequestCost));
    tracker.update_config(config("warn", None));
    let (response, report, reason) = noticed_chat(&context, &dispatcher).await;
    assert!(response.is_ok());
    assert_eq!(reason, Some(BudgetRisk::WarningThreshold));
    settle(tracker, &report, "fixed");
    let (response, denied, reason) = noticed_chat(&context, &dispatcher).await;
    assert!(is_pause(&response.unwrap_err()));
    assert!(denied.attempts().is_empty());
    assert_eq!(reason, Some(BudgetRisk::Depleted));
    assert_eq!(endpoint.count(), 2);
    assert_eq!(rows(&directory).len(), 2);
    assert_eq!(
        tracker
            .budget_balance(BudgetPeriod::Day)
            .unwrap()
            .reported_request_usd,
        1.60
    );
}

#[tokio::test]
async fn compatible_local_preflight_failure_cannot_charge_or_pause_the_next_chat() {
    let endpoint = Endpoint::new(Reply::Text).await;
    let directory = TempDir::new().unwrap();
    let context = tracking_context(config("pause_on_risk", Some(0.6)), &directory);
    let tracker = context.tracker.as_deref().unwrap();
    let invalid = crate::compatible::OpenAiCompatibleModelProvider::builder(PRIMARY)
        .display_name("fixture")
        .base_url(&endpoint.url)
        .auth_style(crate::compatible::AuthStyle::Bearer)
        .extra_body(json!({"model": 17}))
        .build();
    let dispatcher = ProviderDispatch::new(Arc::new(invalid));
    let scope = AccountedChatScope::new();
    let result = TOOL_LOOP_COST_TRACKING_CONTEXT
        .scope(
            Some(context.clone()),
            scope.scope(dispatcher.chat_with_system(None, "synthetic", MODEL, None)),
        )
        .await;
    assert!(result.unwrap_err().to_string().contains("must be a string"));
    let report = scope.take();
    settle(tracker, &report, "unsent");
    assert_eq!((endpoint.count(), report.attempts().len()), (0, 0));
    assert!(
        chat(&context, &dispatch(&endpoint, None, 0))
            .await
            .0
            .is_ok()
    );
    assert_eq!(endpoint.count(), 1);
}

#[tokio::test]
async fn malformed_local_http_header_cannot_reserve_or_create_a_receipt() {
    let endpoint = Endpoint::new(Reply::Text).await;
    let directory = TempDir::new().unwrap();
    let context = tracking_context(config("pause_on_risk", Some(0.60)), &directory);
    let invalid = crate::compatible::OpenAiCompatibleModelProvider::builder(PRIMARY)
        .display_name("fixture")
        .base_url(&endpoint.url)
        .auth_style(crate::compatible::AuthStyle::Bearer)
        .credential(Some("fixture\ninvalid"))
        .build();
    let dispatcher = ProviderDispatch::new(Arc::new(invalid));
    let (result, report) = chat(&context, &dispatcher).await;
    assert!(
        result
            .unwrap_err()
            .downcast_ref::<reqwest::Error>()
            .unwrap()
            .is_builder()
    );
    assert_eq!((endpoint.count(), report.attempts().len()), (0, 0));
    let scope = AccountedChatScope::new();
    let messages = [ChatMessage::user("unsent stream")];
    TOOL_LOOP_COST_TRACKING_CONTEXT
        .scope(
            Some(context.clone()),
            scope.scope(async {
                let mut stream = dispatcher.stream_chat(
                    ChatRequest::new(&messages),
                    MODEL,
                    None,
                    StreamOptions::new(true),
                );
                assert!(stream.next().await.unwrap().is_err());
            }),
        )
        .await;
    assert_eq!((endpoint.count(), scope.take().attempts().len()), (0, 0));
    assert!(
        chat(&context, &dispatch(&endpoint, None, 0))
            .await
            .0
            .is_ok()
    );
    assert_eq!(endpoint.count(), 1);
}

#[tokio::test]
async fn cancellation_after_a_stream_post_persists_one_uncertain_receipt() {
    let endpoint = Endpoint::new(Reply::Pending).await;
    let directory = TempDir::new().unwrap();
    let context = tracking_context(config("pause_on_risk", Some(0.6)), &directory);
    let tracker = context.tracker.as_deref().unwrap();
    let dispatcher = dispatch(&endpoint, None, 1);
    let scope = AccountedChatScope::new();
    let messages = [ChatMessage::user("cancelled stream")];
    TOOL_LOOP_COST_TRACKING_CONTEXT.scope(Some(context.clone()), scope.scope(async {
        let open = || dispatcher.stream_chat(ChatRequest::new(&messages), MODEL, None, StreamOptions::new(true));
        drop(open());
        assert_eq!(endpoint.count(), 0);
        let mut stream = open();
        tokio::select! {
            result = stream.next() => panic!("pending fixture unexpectedly completed {result:?}"),
            _ = tokio::time::timeout(std::time::Duration::from_secs(5), endpoint.received.notified()) => {
                assert_eq!(endpoint.count(), 1);
            }
        }
    })).await;
    let report = scope.take();
    assert_eq!(report.attempts().len(), 1);
    settle(tracker, &report, "cancelled");
    endpoint.release.notify_one();
    let receipt = rows(&directory);
    assert_eq!(receipt.len(), 1);
    assert_eq!(receipt[0].id, report.attempts()[0].id.to_string());
    assert!(!receipt[0].attempt.as_ref().unwrap().accepted);
    assert_eq!(
        receipt[0].usage_status(),
        zeroclaw_config::cost::UsageStatus::OutcomeUnknown
    );
    assert_eq!(receipt[0].known_cost_usd(), None);
    let (response, denied, reason) = noticed_chat(&context, &dispatcher).await;
    assert!(is_pause(&response.unwrap_err()));
    assert_eq!(reason, Some(BudgetRisk::UncertainBalance));
    assert!(denied.attempts().is_empty());
    assert_eq!(endpoint.count(), 1);
}

#[tokio::test]
async fn enabled_modes_warn_when_ledger_cannot_open_at_startup() {
    for mode in ["warn", "block", "pause_on_risk"] {
        let endpoint = Endpoint::new(Reply::Text).await;
        let directory = TempDir::new().unwrap();
        let state = directory.path().join("state");
        std::fs::write(&state, b"file in place of state directory").unwrap();
        let tracker = CostTracker::get_or_init_global(config(mode, Some(0.60)), directory.path())
            .expect("an enabled policy must still be reachable from the send");
        let context = ToolLoopCostTrackingContext::new(tracker, Arc::default());
        let (response, report, reason) =
            noticed_chat(&context, &dispatch(&endpoint, None, 0)).await;
        assert_eq!(reason, Some(BudgetRisk::Unavailable), "{mode}");
        if mode == "pause_on_risk" {
            assert!(is_pause(&response.unwrap_err()));
            assert_eq!((endpoint.count(), report.attempts().len()), (0, 0));
        } else {
            assert!(response.is_ok());
            assert_eq!((endpoint.count(), report.attempts().len()), (1, 1));
        }
    }
}
