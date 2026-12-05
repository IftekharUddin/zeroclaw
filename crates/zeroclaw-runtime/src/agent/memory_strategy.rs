use super::loop_::ResolvedModelAccess;
use std::sync::Arc;
use zeroclaw_api::memory_traits::{Memory, MemoryStrategy};
use zeroclaw_api::model_provider::{ChatMessage, ChatRequest, ModelProvider};
use zeroclaw_config::schema::MemoryConfig;

pub struct DefaultMemoryStrategy {
    memory: Arc<dyn Memory>,
    memory_config: zeroclaw_config::schema::MemoryConfig,
    workspace_dir: std::path::PathBuf,
}

impl DefaultMemoryStrategy {
    pub fn new(
        memory: Arc<dyn Memory>,
        memory_config: zeroclaw_config::schema::MemoryConfig,
        workspace_dir: impl Into<std::path::PathBuf>,
    ) -> Self {
        Self {
            memory,
            memory_config,
            workspace_dir: workspace_dir.into(),
        }
    }

    /// Convenience constructor that takes the live `MemoryConfig` so
    /// `run_governance` uses the operator's actual settings (archive
    /// windows, hygiene toggle, etc.) rather than hardcoded defaults.
    pub fn with_config(
        memory: Arc<dyn Memory>,
        memory_config: zeroclaw_config::schema::MemoryConfig,
        workspace_dir: impl Into<std::path::PathBuf>,
    ) -> Self {
        Self::new(memory, memory_config, workspace_dir)
    }
}

/// Extract and store chat memories through the same accounted call used for
/// one-shot turn queries. Memory writes take place only after model settlement.
pub async fn consolidate_chat_turn(
    access: &ResolvedModelAccess<'_>,
    memory: &dyn Memory,
    config: &MemoryConfig,
    user_message: &str,
    assistant_response: &str,
) -> anyhow::Result<()> {
    zeroclaw_memory::consolidation::consolidate_turn_with_query(
        memory,
        config,
        user_message,
        assistant_response,
        |system, prompt| async move {
            let messages = [ChatMessage::system(system), ChatMessage::user(prompt)];
            let response = access
                .run_model_query(
                    ChatRequest {
                        messages: &messages,
                        tools: None,
                        thinking: None,
                    },
                    &mut Vec::new(),
                )
                .await?;
            Ok(response.text.unwrap_or_default())
        },
    )
    .await
}

#[async_trait::async_trait]
impl MemoryStrategy for DefaultMemoryStrategy {
    async fn consolidate_turn(
        &self,
        user_message: &str,
        assistant_response: &str,
        provider: &dyn ModelProvider,
        model: &str,
        temperature: Option<f64>,
    ) -> anyhow::Result<()> {
        let access = ResolvedModelAccess {
            model_provider: provider,
            provider_name: provider.alias(),
            model,
            dispatch_model: model,
            temperature,
        };
        consolidate_chat_turn(
            &access,
            self.memory.as_ref(),
            &self.memory_config,
            user_message,
            assistant_response,
        )
        .await
    }

    async fn run_governance(&self) -> anyhow::Result<()> {
        // Delegate to the existing hygiene routine.
        // Phase 1: `hygiene::run_if_due` returns `Result<()>`.
        // A structured report will be wired in a follow-up when hygiene
        // exposes per-action counters.
        zeroclaw_memory::hygiene::run_if_due(&self.memory_config, &self.workspace_dir)
    }
}
