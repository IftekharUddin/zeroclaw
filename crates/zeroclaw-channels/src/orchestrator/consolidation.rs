//! Post-turn memory consolidation for chat sessions.

use zeroclaw_api::model_provider::ModelProvider;
use zeroclaw_config::schema::Config;
use zeroclaw_runtime::agent::agent::build_session_model_provider;
use zeroclaw_runtime::agent::cost::{TOOL_LOOP_COST_TRACKING_CONTEXT, ToolLoopCostTrackingContext};
pub use zeroclaw_runtime::agent::memory_strategy::consolidate_chat_turn;

/// Resolve provider, model, and temperature for post-turn memory consolidation
/// from the live provider reference the agent reports after the turn.
///
/// A mid-session model switch replaces the agent's active provider and model
/// together without touching the agent's configured default, so consolidation
/// must be built from that live pair. Returns `None` when the reference no
/// longer resolves (e.g. removed by config reload or not a dotted
/// `<family>.<alias>`), in which case consolidation is skipped rather than
/// silently rerouted to an unrelated entry.
pub fn build_consolidation_model(
    config: &Config,
    provider_ref: &str,
    model: &str,
) -> Option<(Box<dyn ModelProvider>, String, Option<f64>)> {
    let (provider_type, provider_alias) = provider_ref.split_once('.')?;
    let entry = config
        .providers
        .models
        .find(provider_type, provider_alias)?;
    let (provider, _, resolved_model, _) =
        build_session_model_provider(config, provider_ref, Some(model)).ok()?;
    Some((provider, resolved_model, entry.temperature))
}

/// Associate a model operation with the chat, turn, and cost tracker that requested it.
pub async fn scope_chat_cost<F: std::future::Future>(
    session: String,
    turn: &str,
    cost: Option<ToolLoopCostTrackingContext>,
    future: F,
) -> F::Output {
    zeroclaw_runtime::agent::loop_::scope_session_key(
        Some(session),
        TOOL_LOOP_COST_TRACKING_CONTEXT.scope(
            cost,
            zeroclaw_providers::dispatch::scope_accounting_turn(turn, future),
        ),
    )
    .await
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;

    use serde_json::{Value, json};
    use std::path::Path;
    use std::time::Duration;
    use wiremock::{Mock, MockServer, Request, ResponseTemplate, matchers::method};
    use zeroclaw_config::cost::{CostRecord, CostSource};
    use zeroclaw_config::schema::{CustomModelProviderConfig, ModelProviderConfig};

    /// Both chat surfaces use the configured factory and perform real HTTP calls.
    pub(in crate::orchestrator) async fn mock_consolidation_provider(
        config: &mut Config,
        requests: u64,
    ) -> MockServer {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(|req: &Request| {
                let body = req.body_json::<Value>().unwrap();
                let messages = body["messages"].as_array().unwrap();
                let is_classifier = messages.iter().any(|msg| {
                    msg["content"].as_str().is_some_and(|text| {
                        text.starts_with(
                            "Decide whether the assistant should send any visible reply",
                        )
                    })
                });
                let is_consolidation = messages.iter().any(|msg| {
                    msg["content"].as_str().is_some_and(|text| {
                        text.starts_with("You are a memory consolidation engine")
                    })
                });
                let (text, input, output) = if is_classifier {
                    ("REPLY", 20, 3)
                } else if is_consolidation {
                    (r#"{"history_entry":"fixture","memory_update":null}"#, 30, 5)
                } else {
                    ("Foreground reply", 50, 10)
                };
                let usage = json!({"prompt_tokens": input, "completion_tokens": output});
                let response = ResponseTemplate::new(200);
                if body["stream"] == true {
                    let chunk = json!({
                        "choices": [{"delta": {"content": text}, "finish_reason": "stop"}],
                        "usage": usage
                    });
                    response.set_body_raw(
                        format!("data: {chunk}\n\ndata: [DONE]\n\n"),
                        "text/event-stream",
                    )
                } else {
                    response.set_body_json(json!({
                        "choices": [{"message": {"role": "assistant", "content": text}}],
                        "usage": usage
                    }))
                }
            })
            .expect(requests)
            .mount(&server)
            .await;
        config.providers.models.custom.insert(
            "fixture".into(),
            CustomModelProviderConfig {
                base: ModelProviderConfig {
                    model: Some("test-model".into()),
                    uri: Some(server.uri()),
                    api_key: Some("fixture".into()),
                    pricing: [
                        ("test-model.input".into(), 1_000.0),
                        ("test-model.output".into(), 1_000.0),
                    ]
                    .into(),
                    ..Default::default()
                },
            },
        );
        config.reliability.provider_retries = 0;
        server
    }

    pub(in crate::orchestrator) async fn assert_consolidation_rows(
        dir: &Path,
        session: &str,
        source: CostSource,
        expected: &[(u64, u64, f64)],
    ) {
        let ledger = dir.join("state/costs.jsonl");
        let rows = tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                if let Ok(raw) = std::fs::read_to_string(&ledger)
                    && raw.ends_with('\n')
                    && raw.lines().count() >= expected.len()
                {
                    break raw
                        .lines()
                        .map(|line| serde_json::from_str::<CostRecord>(line).unwrap())
                        .collect::<Vec<_>>();
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("all dispatched chat requests must settle");
        assert_eq!(rows.len(), expected.len());
        for (row, &(input, output, charge)) in rows.iter().zip(expected) {
            assert_eq!(row.conversation_id.as_deref(), Some(session));
            assert_eq!(row.agent_alias.as_deref(), Some("test-agent"));
            let attempt = row.attempt.as_ref().unwrap();
            assert!(attempt.accepted);
            assert_eq!(attempt.provider_ref, "custom.fixture");
            assert_eq!(row.cost_source(), source);
            assert_eq!(
                (row.usage.input_tokens, row.usage.output_tokens),
                (input, output)
            );
            assert!((row.known_cost_usd().unwrap() - charge).abs() < 1e-9);
        }
        let origin = rows[0]
            .attempt
            .as_ref()
            .unwrap()
            .turn_id
            .as_deref()
            .unwrap();
        let mut calls = std::collections::HashSet::new();
        for row in &rows {
            let attempt = row.attempt.as_ref().unwrap();
            assert_eq!(attempt.turn_id.as_deref(), Some(origin));
            assert!(calls.insert(&attempt.call_id));
        }
    }

    #[test]
    fn build_consolidation_model_skips_missing_or_invalid_provider_refs() {
        let config = Config::default();
        assert!(build_consolidation_model(&config, "not-dotted", "m").is_none());
        assert!(build_consolidation_model(&config, "ollama.missing", "m").is_none());
    }
}
