//! The resolved per-agent execution context the turn engine requires.

use std::sync::{Arc, Mutex};

use zeroclaw_api::model_provider::{ChatRequest, ChatResponse, SemanticEmptyTerminalCompletion};
use zeroclaw_config::schema::{MultimodalConfig, PacingConfig, ResolvedContextLimits};
use zeroclaw_providers::dispatch::{AccountedChatScope, with_exact_dispatch_route};
use zeroclaw_providers::{ModelProvider, ProviderDispatch, multimodal};

use super::{ContextLimitsResolver, LoopKnobs, ModelSwitchCallback};
use crate::agent::tool_receipts::ReceiptGenerator;
use crate::approval::ApprovalManager;
use crate::hooks::HookRunner;
use crate::observability::Observer;
use crate::security::SecurityPolicy;
use crate::tools::ActivatedToolSet;
use crate::tools::scoped::ScopedToolRegistry;

/// The resolved model binding: which provider, model, and temperature a turn
/// uses. The base layer any LLM call needs; [`ResolvedAgentExecution`] composes
/// it. Field names mirror the engine's former flat fields so the loop body is
/// unchanged after destructuring.
pub struct ResolvedModelAccess<'a> {
    pub model_provider: &'a dyn ModelProvider,
    /// Provider profile that actually serves this request.
    pub provider_name: &'a str,
    /// Model that actually serves this request.
    pub model: &'a str,
    /// Selector sent to `model_provider`. Routed providers may require a
    /// `hint:<name>` selector even though `model` records the resolved model.
    pub dispatch_model: &'a str,
    pub temperature: Option<f64>,
}

/// Owned per-attempt usage summary for a finished `run_model_query` call.
/// The seam settles costs but owns no event sink, so callers that do (the
/// max-iteration summary path) project these as `TurnEvent::Usage` to keep
/// the gateway ledger complete.
#[derive(Debug, Clone)]
pub struct SettledAttemptSummary {
    pub provider_ref: String,
    pub model: String,
    pub input_tokens: Option<u64>,
    pub cached_input_tokens: Option<u64>,
    pub output_tokens: Option<u64>,
    pub cost_usd: Option<f64>,
    pub accepted: bool,
    /// Display-only estimate of the summary request's input tokens, set by
    /// the caller when the provider omitted `input_tokens`. Rejected attempts
    /// leave this `None`; accounting reads only `input_tokens`.
    pub estimated_input_tokens: Option<u64>,
}

/// A timeout or cancelled caller can drop the provider future after it sent a
/// request. Settle the surviving observations while the caller's cost scope
/// is still in effect, even when it can no longer receive a summary.
struct UnfinishedQuery<'a>(Option<&'a AccountedChatScope>);

impl Drop for UnfinishedQuery<'_> {
    fn drop(&mut self) {
        if let Some(scope) = self.0.take() {
            let (attempts, _, _) = scope.take().into_attempts_and_parts();
            crate::agent::cost::settle_provider_attempts(attempts, None);
        }
    }
}

impl ResolvedModelAccess<'_> {
    pub async fn run_model_query(
        &self,
        request: ChatRequest<'_>,
        settled_out: &mut Vec<SettledAttemptSummary>,
    ) -> anyhow::Result<ChatResponse> {
        // Fail closed before spending a provider call when the enclosing turn's
        // cost budget is already exhausted. No-op when unscoped.
        crate::agent::turn::provider_call::enforce_tool_loop_budget()?;
        // This one-shot seam does not run the full multimodal preparation
        // (`prepare_messages_for_provider`): callers that want images in the
        // request normalize before calling, and the max-iteration graceful
        // summary does. As a fail-closed backstop for every other caller,
        // loadable audio markers are replaced with a placeholder here, and
        // image references that are not inline `data:` URIs are dropped the
        // same way: a path or URL marker in a legacy body becomes a
        // placeholder, while a declared carrier keeps its body verbatim and
        // loses only the undeliverable attachments from its declared list.
        // Both helpers borrow the input untouched when clean.
        let ChatRequest {
            messages,
            tools,
            thinking,
        } = request;
        let sanitized = multimodal::sanitize_audio_markers(messages);
        let sanitized = multimodal::sanitize_image_markers(&sanitized);
        let request = ChatRequest {
            messages: &sanitized,
            tools,
            thinking,
        };
        let dispatcher = ProviderDispatch::from_ref(self.model_provider);
        let scope = AccountedChatScope::new();
        let mut unfinished = UnfinishedQuery(Some(&scope));
        let result = scope
            // The route identity records the model that actually serves this
            // request, while the dispatch call keeps the provider-facing
            // selector: a routed provider may need `hint:<name>` even though
            // `model` already records the resolved model behind that hint.
            .scope(with_exact_dispatch_route(
                self.provider_name.to_string(),
                self.model.to_string(),
                dispatcher.chat(request, self.dispatch_model, self.temperature),
            ))
            .await;
        unfinished.0 = None;
        if result.is_ok() {
            scope.mark_logical_success();
        }
        let (attempts, _, accepted_route) = scope.take().into_attempts_and_parts();
        let result = result.and_then(|response| {
            if response.is_semantically_empty_terminal() {
                Err(anyhow::Error::new(SemanticEmptyTerminalCompletion))
            } else {
                Ok(response)
            }
        });
        let accepted_index = if result.is_ok() {
            zeroclaw_providers::dispatch::commit_accepted_provider_route(accepted_route);
            attempts.len().checked_sub(1)
        } else {
            None
        };
        settled_out.extend(crate::agent::cost::settle_provider_attempts(
            attempts,
            accepted_index,
        ));
        result
    }
}

pub struct ResolvedAgentExecution<'a> {
    /// Provider + model + temperature.
    pub model_access: ResolvedModelAccess<'a>,
    /// The tools available this turn, sealed as a [`ScopedToolRegistry`] so the
    /// engine can only be handed a registry minted by `assemble()` (the seal).
    pub tools_registry: &'a ScopedToolRegistry,
    /// Telemetry/audit sink.
    pub observer: &'a dyn Observer,
    /// Suppress stderr output (subagents/reviews run silent).
    pub silent: bool,
    /// Approval policy + back-channel; `None` for paths that never prompt.
    pub approval: Option<&'a ApprovalManager>,
    /// The agent's filesystem policy, applied by the no-vision image-marker
    /// gate so a local marker counts as resolvable only when the agent's own
    /// file tools could read it. `None` on configless (test) paths, where the
    /// gate fails closed to a degrade. The gate lives in
    /// `crate::agent::turn::vision_route::resolve_vision_provider`.
    pub security: Option<&'a SecurityPolicy>,
    /// Vision-model routing config.
    pub multimodal_config: &'a MultimodalConfig,
    /// Full config, for resolving the configured `vision_model_provider`'s
    /// alias-specific runtime options (the `vision` override, endpoint URI,
    /// credentials) on the vision route. `None` on configless (test) paths,
    /// where the route falls back to the legacy factory.
    pub config: Option<&'a zeroclaw_config::schema::Config>,
    /// Agentic loop iteration cap.
    pub max_tool_iterations: usize,
    /// Lifecycle hooks; `None` when unconfigured.
    pub hooks: Option<&'a HookRunner>,
    /// Tools the policy denies (never invoked).
    pub excluded_tools: &'a [String],
    /// Tools exempt from call-dedup.
    pub dedup_exempt_tools: &'a [String],
    /// Activation set for on-demand (tool_search) MCP tools; shared so activated
    /// tools persist across iterations.
    pub activated_tools: Option<&'a Arc<Mutex<ActivatedToolSet>>>,
    /// Back-channel for the `model_switch` tool.
    pub model_switch_callback: Option<ModelSwitchCallback>,
    /// Loop-detection / ignore-tools / timing policy.
    pub pacing: &'a PacingConfig,
    /// Reject malformed tool-call protocol.
    pub strict_tool_parsing: bool,
    /// Allow concurrent tool execution.
    pub parallel_tools: bool,
    /// Truncation limit for tool outputs.
    pub max_tool_result_chars: usize,
    pub keep_tool_context_turns: usize,
    /// Capacity and proactive-trim budget resolved together for the selected
    /// route at the turn boundary.
    pub context_limits: ResolvedContextLimits,
    /// The turn engine's single authority for per-call `(provider, model)`
    /// limits. Daemon-backed agents pass a closure reading the shared live
    /// `Config`; configless (test) paths leave it `None` and the loop uses
    /// `context_limits`. Prevents recomputing capacity from a stale config
    /// snapshot when the active route or live config changes mid-turn.
    pub context_limits_resolver: Option<ContextLimitsResolver>,
    /// Tool-receipt tracer; `None` when receipts are off.
    pub receipt_generator: Option<&'a ReceiptGenerator>,
    /// Fine-grained loop behavior flags.
    pub knobs: &'a LoopKnobs,
}

/// The per-turn I/O wiring half of [`ResolvedAgentExecution::resolve`]'s input:
/// the borrowed sinks, channels, and policy handles a path holds for the turn.
/// A grouped input layer (not stored state); `resolve` spreads it into the bundle.
pub struct ResolvedIo<'a> {
    pub tools_registry: &'a ScopedToolRegistry,
    pub observer: &'a dyn Observer,
    pub silent: bool,
    pub approval: Option<&'a ApprovalManager>,
    /// Filesystem policy for the no-vision image-marker gate; `None` on
    /// configless (test) paths. See [`ResolvedAgentExecution::security`].
    pub security: Option<&'a SecurityPolicy>,
    pub multimodal_config: &'a MultimodalConfig,
    /// Full config for vision-route provider-alias resolution; `None` on
    /// configless (test) paths. See [`ResolvedAgentExecution::config`].
    pub config: Option<&'a zeroclaw_config::schema::Config>,
    pub hooks: Option<&'a HookRunner>,
    pub activated_tools: Option<&'a Arc<Mutex<ActivatedToolSet>>>,
    pub model_switch_callback: Option<ModelSwitchCallback>,
    pub receipt_generator: Option<&'a ReceiptGenerator>,
}

/// The resolved per-agent runtime knobs half of [`ResolvedAgentExecution::resolve`]'s
/// input: the values derived from the agent's resolved config. A grouped input layer
/// (not stored state); `resolve` spreads it into the bundle.
pub struct ResolvedRuntimeKnobs<'a> {
    pub max_tool_iterations: usize,
    pub excluded_tools: &'a [String],
    pub dedup_exempt_tools: &'a [String],
    pub pacing: &'a PacingConfig,
    pub strict_tool_parsing: bool,
    pub parallel_tools: bool,
    pub max_tool_result_chars: usize,
    pub keep_tool_context_turns: usize,
    pub context_limits: ResolvedContextLimits,
    /// Single live limits authority; see [`ResolvedAgentExecution::context_limits_resolver`].
    pub context_limits_resolver: Option<ContextLimitsResolver>,
    pub knobs: &'a LoopKnobs,
}

impl<'a> ResolvedAgentExecution<'a> {
    pub fn resolve(
        model_access: ResolvedModelAccess<'a>,
        io: ResolvedIo<'a>,
        runtime: ResolvedRuntimeKnobs<'a>,
    ) -> Self {
        Self {
            model_access,
            tools_registry: io.tools_registry,
            observer: io.observer,
            silent: io.silent,
            approval: io.approval,
            security: io.security,
            multimodal_config: io.multimodal_config,
            config: io.config,
            max_tool_iterations: runtime.max_tool_iterations,
            hooks: io.hooks,
            excluded_tools: runtime.excluded_tools,
            dedup_exempt_tools: runtime.dedup_exempt_tools,
            activated_tools: io.activated_tools,
            model_switch_callback: io.model_switch_callback,
            pacing: runtime.pacing,
            strict_tool_parsing: runtime.strict_tool_parsing,
            parallel_tools: runtime.parallel_tools,
            max_tool_result_chars: runtime.max_tool_result_chars,
            keep_tool_context_turns: runtime.keep_tool_context_turns,
            context_limits: runtime.context_limits,
            context_limits_resolver: runtime.context_limits_resolver,
            receipt_generator: io.receipt_generator,
            knobs: runtime.knobs,
        }
    }
}

#[cfg(test)]
mod run_model_query_tests {
    use super::ResolvedModelAccess;
    use crate::agent::cost::{TOOL_LOOP_COST_TRACKING_CONTEXT, ToolLoopCostTrackingContext};
    use async_trait::async_trait;
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };
    use zeroclaw_api::attribution::{Attributable, ModelProviderKind, ProviderKind, Role};
    use zeroclaw_api::model_provider::{
        ChatRequest, ChatResponse, SemanticEmptyTerminalCompletion, ToolCall,
    };
    use zeroclaw_providers::reliable::ReliableModelProvider;
    use zeroclaw_providers::traits::TokenUsage;
    use zeroclaw_providers::{ChatMessage, ModelProvider, ReliableRejectedCompletionUsage};

    /// Provider stub returning a fixed reply WITH token usage, so the seam's
    /// cost-recording path has something to record.
    struct UsageProvider;

    #[async_trait]
    impl ModelProvider for UsageProvider {
        // Required by the trait but unused: `run_model_query` dispatches through
        // `chat`, which is overridden below to carry token usage.
        async fn chat_with_system(
            &self,
            _system_prompt: Option<&str>,
            _message: &str,
            _model: &str,
            _temperature: Option<f64>,
        ) -> anyhow::Result<String> {
            Ok("ok".to_string())
        }

        async fn chat(
            &self,
            _request: ChatRequest<'_>,
            _model: &str,
            _temperature: Option<f64>,
        ) -> anyhow::Result<ChatResponse> {
            Ok(ChatResponse {
                text: Some("ok".to_string()),
                tool_calls: Vec::new(),
                usage: Some(TokenUsage {
                    reported_cost_usd: None,
                    input_tokens: Some(100),
                    output_tokens: Some(20),
                    cached_input_tokens: None,
                    cache_creation_input_tokens: None,
                }),
                reasoning_content: None,
            })
        }
    }

    impl Attributable for UsageProvider {
        fn role(&self) -> Role {
            Role::Provider(ProviderKind::Model(ModelProviderKind::Custom))
        }
        fn alias(&self) -> &str {
            "usage-provider"
        }
    }

    struct SemanticEmptyThenTextProvider {
        calls: Arc<AtomicUsize>,
        persist_empty: bool,
    }

    #[async_trait]
    impl ModelProvider for SemanticEmptyThenTextProvider {
        async fn chat_with_system(
            &self,
            _system_prompt: Option<&str>,
            _message: &str,
            _model: &str,
            _temperature: Option<f64>,
        ) -> anyhow::Result<String> {
            anyhow::bail!("unused")
        }

        async fn chat(
            &self,
            _request: ChatRequest<'_>,
            _model: &str,
            _temperature: Option<f64>,
        ) -> anyhow::Result<ChatResponse> {
            let attempt = self.calls.fetch_add(1, Ordering::SeqCst);
            let rejected = self.persist_empty || attempt == 0;
            Ok(ChatResponse {
                text: (!rejected).then(|| "recovered".to_string()),
                tool_calls: Vec::new(),
                usage: Some(TokenUsage {
                    reported_cost_usd: None,
                    input_tokens: Some(80),
                    output_tokens: Some(if rejected { 5 } else { 7 }),
                    cached_input_tokens: None,
                    cache_creation_input_tokens: None,
                }),
                reasoning_content: None,
            })
        }
    }

    impl Attributable for SemanticEmptyThenTextProvider {
        fn role(&self) -> Role {
            Role::Provider(ProviderKind::Model(ModelProviderKind::Custom))
        }

        fn alias(&self) -> &str {
            "semantic-empty-test"
        }
    }

    struct DirectResponseProvider {
        response: ChatResponse,
    }

    #[async_trait]
    impl ModelProvider for DirectResponseProvider {
        async fn chat_with_system(
            &self,
            _system_prompt: Option<&str>,
            _message: &str,
            _model: &str,
            _temperature: Option<f64>,
        ) -> anyhow::Result<String> {
            anyhow::bail!("unused")
        }

        async fn chat(
            &self,
            _request: ChatRequest<'_>,
            _model: &str,
            _temperature: Option<f64>,
        ) -> anyhow::Result<ChatResponse> {
            Ok(self.response.clone())
        }
    }

    impl Attributable for DirectResponseProvider {
        fn role(&self) -> Role {
            Role::Provider(ProviderKind::Model(ModelProviderKind::Custom))
        }

        fn alias(&self) -> &str {
            "direct-response-test"
        }
    }

    fn access(provider: &UsageProvider) -> ResolvedModelAccess<'_> {
        ResolvedModelAccess {
            model_provider: provider,
            provider_name: "custom",
            model: "test-model",
            dispatch_model: "test-model",
            temperature: None,
        }
    }

    fn direct_access(provider: &DirectResponseProvider) -> ResolvedModelAccess<'_> {
        ResolvedModelAccess {
            model_provider: provider,
            provider_name: "custom",
            model: "test-model",
            dispatch_model: "test-model",
            temperature: None,
        }
    }

    // Unscoped: no cost-tracking context on the task. Budget-gate allows (no-op),
    // usage recording is skipped, and the call still returns the provider's
    // response. This is the tests / CLI-without-cost shape.
    #[tokio::test]
    async fn run_model_query_returns_response_and_no_op_meters_when_unscoped() {
        let provider = UsageProvider;
        let messages = [ChatMessage::user("hi")];
        let resp = access(&provider)
            .run_model_query(
                ChatRequest {
                    messages: &messages,
                    tools: None,
                    thinking: None,
                },
                &mut Vec::new(),
            )
            .await
            .expect("query ok");
        assert_eq!(resp.text.as_deref(), Some("ok"));
    }

    #[tokio::test]
    async fn openrouter_query_persists_provider_charges_and_unknowns_once() {
        use serde_json::json;
        use std::collections::HashMap;
        use wiremock::{
            Mock, MockServer, ResponseTemplate,
            matchers::{method, path},
        };
        use zeroclaw_config::cost::{CostRecord, CostSource, CostTracker};
        use zeroclaw_providers::openrouter::OpenRouterModelProvider;

        let dir = tempfile::tempdir().unwrap();
        let tracker = Arc::new(CostTracker::new(Default::default(), dir.path()).unwrap());
        let server = MockServer::start().await;
        let provider = OpenRouterModelProvider::builder("primary")
            .credential(Some("fixture"))
            .test_base_url(&server.uri())
            .build();
        let model = "fixture-model";
        let provider_ref = "openrouter.primary";
        let rates = HashMap::from([
            (format!("{model}.input"), 3.0),
            (format!("{model}.output"), 15.0),
        ]);
        let ctx = ToolLoopCostTrackingContext::new(
            Arc::clone(&tracker),
            Arc::new(HashMap::from([(provider_ref.to_owned(), rates)])),
        );
        let messages = [ChatMessage::user("fixture")];
        // At the configured rates the token-only request costs $0.006.
        let cases = [
            (
                true,
                json!({"prompt_tokens":1000,"completion_tokens":200,"cost":0.125}),
                Some(1000),
                Some(200),
                CostSource::ProviderReported,
                Some(0.125),
            ),
            (
                true,
                json!({"prompt_tokens":1000,"completion_tokens":200,"cost":0}),
                Some(1000),
                Some(200),
                CostSource::ProviderReported,
                Some(0.0),
            ),
            (
                true,
                json!({"cost":0.04}),
                None,
                None,
                CostSource::ProviderReported,
                Some(0.04),
            ),
            (
                true,
                json!({"prompt_tokens":1000,"completion_tokens":200}),
                Some(1000),
                Some(200),
                CostSource::Estimated,
                Some(0.006),
            ),
            (
                true,
                serde_json::Value::Null,
                None,
                None,
                CostSource::Unknown,
                None,
            ),
            (
                false,
                json!({"cost":0.07}),
                None,
                None,
                CostSource::ProviderReported,
                Some(0.07),
            ),
            (
                false,
                json!({"cost":0.0}),
                None,
                None,
                CostSource::ProviderReported,
                Some(0.0),
            ),
            (
                false,
                serde_json::Value::Null,
                None,
                None,
                CostSource::Unknown,
                None,
            ),
        ];
        let request_count = cases.len();
        for (accepted, usage, ..) in &cases {
            let choices = if *accepted {
                json!([{"message":{"role":"assistant","content":"ok"}}])
            } else {
                json!([])
            };
            let endpoint = Mock::given(method("POST"))
                .and(path("/chat/completions"))
                .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                    "choices": choices, "usage": usage
                })))
                .expect(1)
                .mount_as_scoped(&server)
                .await;
            let result = TOOL_LOOP_COST_TRACKING_CONTEXT
                .scope(Some(ctx.clone()), async {
                    ResolvedModelAccess {
                        model_provider: &provider,
                        provider_name: provider_ref,
                        model,
                        dispatch_model: model,
                        temperature: None,
                    }
                    .run_model_query(
                        ChatRequest {
                            messages: &messages,
                            tools: None,
                            thinking: None,
                        },
                        &mut Vec::new(),
                    )
                    .await
                })
                .await;
            if *accepted {
                assert_eq!(result.unwrap().text.as_deref(), Some("ok"));
            } else {
                assert!(
                    result
                        .unwrap_err()
                        .to_string()
                        .contains("No response from OpenRouter")
                );
            }
            drop(endpoint);
        }
        let ledger = std::fs::read_to_string(dir.path().join("state/costs.jsonl")).unwrap();
        let rows: Vec<CostRecord> = ledger
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(rows.len(), cases.len());
        for (row, (accepted, _, input, output, source, amount)) in rows.iter().zip(cases) {
            assert_eq!(row.observed_tokens().input_tokens, input);
            assert_eq!(row.observed_tokens().output_tokens, output);
            assert_eq!(row.cost_source(), source);
            assert_eq!(row.known_cost_usd(), amount);
            let attempt = row.attempt.as_ref().unwrap();
            assert_eq!(attempt.accepted, accepted);
            assert_eq!(attempt.attempt_ordinal, 1);
            assert_eq!(attempt.provider_ref, provider_ref);
        }
        let reopened = CostTracker::new(Default::default(), dir.path()).unwrap();
        let summary = reopened.get_summary().unwrap();
        assert_eq!(tracker.get_summary().unwrap().request_count, request_count);
        assert_eq!(summary.by_model[model].request_count, request_count);
        assert!((summary.daily_cost_usd - 0.241).abs() < 1e-9);
    }

    #[tokio::test]
    async fn openrouter_retry_keeps_charges_from_both_http_requests() {
        use serde_json::json;
        use wiremock::{
            Mock, MockServer, Request, ResponseTemplate,
            matchers::{method, path},
        };
        use zeroclaw_config::cost::{CostRecord, CostSource, CostTracker};
        use zeroclaw_providers::openrouter::OpenRouterModelProvider;
        let server = MockServer::start().await;
        let calls = AtomicUsize::new(0);
        Mock::given(method("POST")).and(path("/chat/completions"))
            .respond_with(move |_: &Request| {
                let body = if calls.fetch_add(1, Ordering::SeqCst) == 0 {
                    json!({"choices":[],"usage":{"cost":0.07}})
                } else {
                    json!({"choices":[{"message":{"role":"assistant","content":"ok"}}],"usage":{"cost":0.31}})
                };
                ResponseTemplate::new(200).set_body_json(body)
            }).expect(2).mount(&server).await;
        let provider = OpenRouterModelProvider::builder("fixture")
            .credential(Some("fixture"))
            .test_base_url(&server.uri())
            .build();
        let route = "openrouter.fixture";
        let reliable =
            ReliableModelProvider::new("fixture", vec![(route.into(), Box::new(provider))], 1, 1);
        let dir = tempfile::tempdir().unwrap();
        let tracker = Arc::new(CostTracker::new(Default::default(), dir.path()).unwrap());
        let ctx = ToolLoopCostTrackingContext::new(Arc::clone(&tracker), Default::default());
        let messages = [ChatMessage::user("fixture")];
        let response = TOOL_LOOP_COST_TRACKING_CONTEXT
            .scope(Some(ctx), async {
                ResolvedModelAccess {
                    model_provider: &reliable,
                    provider_name: route,
                    model: "fixture",
                    dispatch_model: "fixture",
                    temperature: None,
                }
                .run_model_query(
                    ChatRequest {
                        messages: &messages,
                        tools: None,
                        thinking: None,
                    },
                    &mut Vec::new(),
                )
                .await
            })
            .await
            .unwrap();
        assert_eq!(response.text.as_deref(), Some("ok"));
        let ledger = std::fs::read_to_string(dir.path().join("state/costs.jsonl")).unwrap();
        let rows: Vec<CostRecord> = ledger
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(rows.len(), 2);
        let first = rows[0].attempt.as_ref().unwrap();
        let second = rows[1].attempt.as_ref().unwrap();
        assert_eq!(first.call_id, second.call_id);
        assert_eq!((first.attempt_ordinal, second.attempt_ordinal), (1, 2));
        assert!(!first.accepted && second.accepted);
        for (row, amount) in rows.iter().zip([0.07, 0.31]) {
            assert_eq!(row.cost_source(), CostSource::ProviderReported);
            assert_eq!(row.known_cost_usd(), Some(amount));
        }
        assert!((tracker.get_summary().unwrap().daily_cost_usd - 0.38).abs() < 1e-9);
    }

    #[tokio::test]
    async fn dropping_one_shot_after_http_send_records_one_unresolved_request() {
        use wiremock::{Mock, MockServer, Request, ResponseTemplate, matchers::method};
        use zeroclaw_config::cost::{CostRecord, CostSource, CostTracker, UsageStatus};
        use zeroclaw_providers::openrouter::OpenRouterModelProvider;

        let server = MockServer::start().await;
        let sent = Arc::new(tokio::sync::Notify::new());
        let signal = Arc::clone(&sent);
        Mock::given(method("POST"))
            .respond_with(move |_: &Request| {
                signal.notify_one();
                ResponseTemplate::new(200).set_delay(std::time::Duration::from_secs(30))
            })
            .expect(1)
            .mount(&server)
            .await;
        let provider = OpenRouterModelProvider::builder("fixture")
            .credential(Some("fixture"))
            .test_base_url(&server.uri())
            .build();
        let dir = tempfile::tempdir().unwrap();
        let tracker = Arc::new(CostTracker::new(Default::default(), dir.path()).unwrap());
        let ctx = ToolLoopCostTrackingContext::new(tracker, Default::default());
        let messages = [ChatMessage::user("fixture")];
        let access = ResolvedModelAccess {
            model_provider: &provider,
            provider_name: "openrouter.fixture",
            model: "fixture",
            dispatch_model: "fixture",
            temperature: None,
        };
        TOOL_LOOP_COST_TRACKING_CONTEXT.scope(Some(ctx), async {
            let request=ChatRequest {messages:&messages,tools:None,thinking:None};
            let mut settled=Vec::new();
            tokio::select! {
                result=access.run_model_query(request, &mut settled) => panic!("unexpected response before cancellation: {result:?}"),
                ()=sent.notified() => {}
            }
        }).await;
        let raw = std::fs::read_to_string(dir.path().join("state/costs.jsonl")).unwrap();
        let row: CostRecord = serde_json::from_str(raw.trim()).unwrap();
        assert_eq!(row.usage_status(), UsageStatus::OutcomeUnknown);
        assert_eq!(row.cost_source(), CostSource::Unknown);
        assert_eq!(row.known_cost_usd(), None);
        assert!(!row.attempt.as_ref().unwrap().accepted);
    }

    // Scoped: an accumulation-only cost context is present, so the seam records
    // the returned token usage into the turn accumulator (proving budget-gate ->
    // dispatch -> record are wired, not just the dispatch).
    #[tokio::test]
    async fn run_model_query_records_usage_under_cost_scope() {
        let provider = UsageProvider;
        let messages = [ChatMessage::user("hi")];
        let ctx = ToolLoopCostTrackingContext::usage_only();
        let turn_usage = Arc::clone(&ctx.turn_usage);

        let resp = TOOL_LOOP_COST_TRACKING_CONTEXT
            .scope(Some(ctx), async {
                access(&provider)
                    .run_model_query(
                        ChatRequest {
                            messages: &messages,
                            tools: None,
                            thinking: None,
                        },
                        &mut Vec::new(),
                    )
                    .await
            })
            .await
            .expect("query ok");

        assert_eq!(resp.text.as_deref(), Some("ok"));
        let recorded = *turn_usage.lock();
        assert_eq!(recorded.input_tokens, 100);
        assert_eq!(recorded.output_tokens, 20);
    }

    #[tokio::test]
    async fn run_model_query_separates_rejected_reliable_usage_from_context_fill() {
        let calls = Arc::new(AtomicUsize::new(0));
        let reliable = ReliableModelProvider::new(
            "reliable",
            vec![(
                "primary".to_string(),
                Box::new(SemanticEmptyThenTextProvider {
                    calls: Arc::clone(&calls),
                    persist_empty: false,
                }) as Box<dyn ModelProvider>,
            )],
            1,
            1,
        );
        let messages = [ChatMessage::user("hi")];
        let ctx = ToolLoopCostTrackingContext::usage_only();
        let turn_usage = Arc::clone(&ctx.turn_usage);

        let mut summaries = Vec::new();
        let response = TOOL_LOOP_COST_TRACKING_CONTEXT
            .scope(Some(ctx), async {
                ResolvedModelAccess {
                    model_provider: &reliable,
                    provider_name: "reliable",
                    model: "test-model",
                    dispatch_model: "test-model",
                    temperature: None,
                }
                .run_model_query(
                    ChatRequest {
                        messages: &messages,
                        tools: None,
                        thinking: None,
                    },
                    &mut summaries,
                )
                .await
            })
            .await
            .expect("the second Reliable attempt succeeds");

        assert_eq!(
            response.usage.expect("accepted usage").output_tokens,
            Some(7)
        );
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        let recorded = *turn_usage.lock();
        assert_eq!(recorded.input_tokens, 160);
        assert_eq!(recorded.output_tokens, 12);
        assert_eq!(recorded.last_input_tokens, 80);
        // The summary projects exactly what the gateway ledger needs: the
        // rejected first attempt plus the accepted second attempt.
        assert_eq!(summaries.len(), 2);
        assert!(!summaries[0].accepted);
        assert_eq!(summaries[0].input_tokens, Some(80));
        assert_eq!(summaries[0].output_tokens, Some(5));
        assert!(summaries[1].accepted);
        assert_eq!(summaries[1].input_tokens, Some(80));
        assert_eq!(summaries[1].output_tokens, Some(7));
    }

    #[tokio::test]
    async fn run_model_query_records_rejected_reliable_usage_on_exhaustion() {
        let reliable = ReliableModelProvider::new(
            "reliable",
            vec![(
                "primary".to_string(),
                Box::new(SemanticEmptyThenTextProvider {
                    calls: Arc::new(AtomicUsize::new(0)),
                    persist_empty: true,
                }) as Box<dyn ModelProvider>,
            )],
            0,
            1,
        );
        let messages = [ChatMessage::user("hi")];
        let ctx = ToolLoopCostTrackingContext::usage_only();
        let turn_usage = Arc::clone(&ctx.turn_usage);

        let mut summaries = Vec::new();
        let error = TOOL_LOOP_COST_TRACKING_CONTEXT
            .scope(Some(ctx), async {
                ResolvedModelAccess {
                    model_provider: &reliable,
                    provider_name: "reliable",
                    model: "test-model",
                    dispatch_model: "test-model",
                    temperature: None,
                }
                .run_model_query(
                    ChatRequest {
                        messages: &messages,
                        tools: None,
                        thinking: None,
                    },
                    &mut summaries,
                )
                .await
                .expect_err("semantic-empty exhaustion must fail")
            })
            .await;

        assert!(
            error
                .chain()
                .any(|cause| cause.is::<ReliableRejectedCompletionUsage>())
        );
        let recorded = *turn_usage.lock();
        assert_eq!(recorded.input_tokens, 80);
        assert_eq!(recorded.output_tokens, 5);
        assert_eq!(recorded.last_input_tokens, 0);
        // Exhaustion still yields a projectable rejected summary so terminal
        // exits keep the ledger complete.
        assert_eq!(summaries.len(), 1);
        assert!(!summaries[0].accepted);
        assert_eq!(summaries[0].input_tokens, Some(80));
        assert_eq!(summaries[0].output_tokens, Some(5));
    }

    #[tokio::test]
    async fn run_model_query_rejected_cache_write_projection_matches_tracker_record() {
        let workspace = tempfile::TempDir::new().unwrap();
        let tracker = Arc::new(
            crate::cost::CostTracker::new(
                zeroclaw_config::schema::CostConfig::default(),
                workspace.path(),
            )
            .unwrap(),
        );
        let pricing = Arc::new(std::collections::HashMap::from([(
            "custom".to_string(),
            std::collections::HashMap::from([
                ("test-model.input".to_string(), 0.27),
                ("test-model.cached_input".to_string(), 0.027),
                ("test-model.cache_write".to_string(), 0.54),
                ("test-model.output".to_string(), 1.10),
            ]),
        )]));
        let ctx = ToolLoopCostTrackingContext::new(tracker, pricing);
        // A semantically empty terminal response is billed but never
        // accepted: exactly the rejected-attempt shape under test.
        let provider = DirectResponseProvider {
            response: ChatResponse {
                text: Some(String::new()),
                tool_calls: Vec::new(),
                usage: Some(TokenUsage {
                    reported_cost_usd: None,
                    input_tokens: Some(5_000),
                    output_tokens: Some(200),
                    cached_input_tokens: Some(4_000),
                    cache_creation_input_tokens: Some(1_000),
                }),
                reasoning_content: None,
            },
        };
        let messages = [ChatMessage::user("hi")];
        let mut summaries = Vec::new();
        let error = TOOL_LOOP_COST_TRACKING_CONTEXT
            .scope(Some(ctx), async {
                direct_access(&provider)
                    .run_model_query(
                        ChatRequest {
                            messages: &messages,
                            tools: None,
                            thinking: None,
                        },
                        &mut summaries,
                    )
                    .await
                    .expect_err("semantic-empty direct response must fail")
            })
            .await;

        assert!(
            error
                .chain()
                .any(|cause| cause.is::<SemanticEmptyTerminalCompletion>())
        );
        // The rejected summary's projected cost must equal what settlement
        // actually wrote to the tracker ledger for the same attempt.
        assert_eq!(summaries.len(), 1);
        assert!(!summaries[0].accepted);
        assert_eq!(summaries[0].input_tokens, Some(5_000));
        assert_eq!(summaries[0].cached_input_tokens, Some(4_000));
        assert_eq!(summaries[0].output_tokens, Some(200));
        let projected = summaries[0].cost_usd.expect("rejected cost is priced");
        let stored = std::fs::read_to_string(workspace.path().join("state").join("costs.jsonl"))
            .expect("costs.jsonl should be written");
        let record: zeroclaw_config::cost::types::CostRecord =
            serde_json::from_str(stored.lines().next().expect("one record")).unwrap();
        assert_eq!(record.usage.cache_creation_input_tokens, 1_000);
        assert!(
            (projected - record.usage.cost_usd).abs() < 1e-12,
            "rejected projection must match the settled tracker record"
        );

        // Both must price the write band at the write premium.
        let expected = (1_000.0 * 0.54 + 4_000.0 * 0.027 + 200.0 * 1.10) / 1_000_000.0;
        assert!(
            (projected - expected).abs() < 1e-12,
            "projection must price cache writes at the write rate"
        );
    }

    #[tokio::test]
    async fn run_model_query_rejects_direct_semantic_empty_text_before_accepted_accounting() {
        use std::collections::HashMap;
        use zeroclaw_config::cost::{CostRecord, CostSource, CostTracker};

        let workspace = tempfile::tempdir().unwrap();
        let tracker = Arc::new(CostTracker::new(Default::default(), workspace.path()).unwrap());
        let pricing = Arc::new(HashMap::from([(
            "custom".to_string(),
            HashMap::from([
                ("test-model.input".to_string(), 2.0),
                ("test-model.output".to_string(), 8.0),
            ]),
        )]));
        let messages = [ChatMessage::user("hi")];
        let cases = [
            ("", Some(0.125)),
            (" \n\t", Some(0.0)),
            ("<think>internal reasoning</think>", None),
        ];
        for (text, charge) in cases {
            let provider = DirectResponseProvider {
                response: ChatResponse {
                    text: Some(text.to_string()),
                    tool_calls: Vec::new(),
                    usage: Some(TokenUsage {
                        reported_cost_usd: charge,
                        input_tokens: Some(80),
                        output_tokens: Some(5),
                        cached_input_tokens: None,
                        cache_creation_input_tokens: None,
                    }),
                    reasoning_content: None,
                },
            };
            let ctx = ToolLoopCostTrackingContext::new(tracker.clone(), pricing.clone());
            let turn_usage = Arc::clone(&ctx.turn_usage);
            let error = TOOL_LOOP_COST_TRACKING_CONTEXT
                .scope(Some(ctx), async {
                    direct_access(&provider)
                        .run_model_query(
                            ChatRequest {
                                messages: &messages,
                                tools: None,
                                thinking: None,
                            },
                            &mut Vec::new(),
                        )
                        .await
                        .expect_err("direct semantic-empty response must fail")
                })
                .await;

            assert!(
                error
                    .chain()
                    .any(|cause| cause.is::<SemanticEmptyTerminalCompletion>())
            );
            let recorded = *turn_usage.lock();
            assert_eq!(recorded.input_tokens, 80, "case {text:?}");
            assert_eq!(recorded.output_tokens, 5, "case {text:?}");
            assert_eq!(recorded.last_input_tokens, 0, "case {text:?}");
        }
        let ledger = std::fs::read_to_string(workspace.path().join("state/costs.jsonl")).unwrap();
        let rows: Vec<CostRecord> = ledger
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(rows.len(), cases.len());
        for (row, (_, charge)) in rows.iter().zip(cases) {
            assert!(!row.attempt.as_ref().unwrap().accepted);
            let source = if charge.is_some() {
                CostSource::ProviderReported
            } else {
                CostSource::Estimated
            };
            assert_eq!(row.cost_source(), source);
            // 80 input at $2/M and 5 output at $8/M give a $0.0002 estimate.
            assert!((row.known_cost_usd().unwrap() - charge.unwrap_or(0.0002)).abs() < 1e-12);
        }
    }

    #[tokio::test]
    async fn run_model_query_keeps_direct_tool_only_response_valid() {
        let provider = DirectResponseProvider {
            response: ChatResponse {
                text: None,
                tool_calls: vec![ToolCall {
                    id: "call_1".to_string(),
                    name: "read_file".to_string(),
                    arguments: "{}".to_string(),
                    extra_content: None,
                }],
                usage: Some(TokenUsage {
                    reported_cost_usd: None,
                    input_tokens: Some(80),
                    output_tokens: Some(5),
                    cached_input_tokens: None,
                    cache_creation_input_tokens: None,
                }),
                reasoning_content: None,
            },
        };
        let messages = [ChatMessage::user("hi")];
        let ctx = ToolLoopCostTrackingContext::usage_only();
        let turn_usage = Arc::clone(&ctx.turn_usage);

        let response = TOOL_LOOP_COST_TRACKING_CONTEXT
            .scope(Some(ctx), async {
                direct_access(&provider)
                    .run_model_query(
                        ChatRequest {
                            messages: &messages,
                            tools: None,
                            thinking: None,
                        },
                        &mut Vec::new(),
                    )
                    .await
            })
            .await
            .expect("a direct tool-only response remains valid");

        assert!(response.has_tool_calls());
        let recorded = *turn_usage.lock();
        assert_eq!(recorded.input_tokens, 80);
        assert_eq!(recorded.output_tokens, 5);
        assert_eq!(recorded.last_input_tokens, 80);
    }
}
