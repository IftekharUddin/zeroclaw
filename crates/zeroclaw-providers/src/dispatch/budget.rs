//! Cost scope shared by the turn recorder and the actual provider send.
use parking_lot::Mutex;
use std::collections::HashMap;
use std::sync::Arc;
use zeroclaw_config::cost::CostTracker;

pub type ModelProviderPricing = HashMap<String, HashMap<String, f64>>;

/// Per-scope token/cost accumulator derived from the usage events emitted
/// during a single task-local runtime invocation.
///
/// `input_tokens`/`output_tokens`/`cost_usd` accumulate every billable
/// attempt (accepted + rejected) for budgets, persistence, and peer scopes.
/// `last_input_tokens` is the accepted-only context-window fill: only the
/// accepted attempt may set it (see `settle_provider_attempts` and the
/// accepted-response record paths). It is a separate fact from the totals —
/// do not derive one from the other.
#[derive(Default, Clone, Copy, Debug)]
pub struct TurnUsage {
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cost_usd: f64,
    pub last_input_tokens: u64,
}

/// Context for cost tracking within the tool call loop.
/// Scoped via `tokio::task_local!` at call sites (channels, gateway).
#[derive(Clone)]
pub struct ToolLoopCostTrackingContext {
    /// Shared cost tracker. `None` for usage-only contexts that accumulate
    /// per-turn token totals without persisting cost records or enforcing
    /// budgets (see [`Self::usage_only`]).
    pub tracker: Option<Arc<CostTracker>>,
    pub model_provider_pricing: Arc<ModelProviderPricing>,
    /// Per-scope usage accumulator so wrapping code can read token/cost
    /// totals after the scoped future exits (without racing concurrent
    /// traffic sharing the same tracker).
    pub turn_usage: Arc<Mutex<TurnUsage>>,
    /// Alias of the agent driving this turn. Stamped onto persisted
    /// `CostRecord`s so `/api/cost?agent=<alias>` can attribute spend.
    pub agent_alias: Option<String>,
}

impl ToolLoopCostTrackingContext {
    pub fn new(
        tracker: Arc<CostTracker>,
        model_provider_pricing: Arc<ModelProviderPricing>,
    ) -> Self {
        Self {
            tracker: Some(tracker),
            model_provider_pricing,
            turn_usage: Arc::new(Mutex::new(TurnUsage::default())),
            agent_alias: None,
        }
    }

    pub fn usage_only() -> Self {
        Self {
            tracker: None,
            model_provider_pricing: Arc::new(ModelProviderPricing::new()),
            turn_usage: Arc::new(Mutex::new(TurnUsage::default())),
            agent_alias: None,
        }
    }

    /// Attach an agent alias to this context so subsequent
    /// `record_tool_loop_cost_usage` calls stamp records with it.
    #[must_use]
    pub fn with_agent_alias(mut self, agent_alias: impl Into<String>) -> Self {
        self.agent_alias = Some(agent_alias.into());
        self
    }

    pub fn snapshot_turn_usage(&self) -> TurnUsage {
        TOOL_LOOP_TURN_USAGE
            .try_with(|turn_usage| turn_usage.as_ref().map(|u| *u.lock()).unwrap_or_default())
            .unwrap_or_else(|_| *self.turn_usage.lock())
    }
}

tokio::task_local! {
    pub static TOOL_LOOP_COST_TRACKING_CONTEXT: Option<ToolLoopCostTrackingContext>;
}

tokio::task_local! {
    pub static TOOL_LOOP_TURN_USAGE: Option<Arc<Mutex<TurnUsage>>>;
}

use super::accounting::{BudgetLeaf, current_budget_leaf};
use uuid::Uuid;
use zeroclaw_api::agent::{BudgetRisk, TurnEvent};
use zeroclaw_api::turn_stop::{TurnStop, TurnStopCode};

tokio::task_local! {
    /// The main turn's existing event stream. No budget or spend data is copied here.
    pub static BUDGET_NOTICE_SINK: Option<BudgetNoticeSink>;
}

#[derive(Clone)]
pub struct BudgetNoticeSink {
    sender: tokio::sync::mpsc::Sender<TurnEvent>,
    notified: Arc<std::sync::atomic::AtomicBool>,
}

impl BudgetNoticeSink {
    pub fn new(sender: tokio::sync::mpsc::Sender<TurnEvent>) -> Self {
        Self {
            sender,
            notified: Arc::default(),
        }
    }

    fn notify(&self, reason: BudgetRisk) {
        if !self.notified.load(std::sync::atomic::Ordering::Relaxed)
            && let Ok(slot) = self.sender.try_reserve()
            && !self
                .notified
                .swap(true, std::sync::atomic::Ordering::Relaxed)
        {
            slot.send(TurnEvent::BudgetRisk { reason });
        }
    }
}

/// Forward an admission notice from the earlier turn-level cap check.
pub fn notify_depleted() {
    let _ = BUDGET_NOTICE_SINK.try_with(|sink| {
        if let Some(sink) = sink {
            sink.notify(BudgetRisk::Depleted);
        }
    });
}

/// Context for a single generation transport. Capture before spawning a worker.
/// Unscoped callers keep their existing behavior.
pub(crate) struct SendBudget {
    tracker: Option<Arc<CostTracker>>,
    alias: Option<String>,
    notice: Option<BudgetNoticeSink>,
    leaf: Option<BudgetLeaf>,
}

impl SendBudget {
    pub(crate) fn capture() -> Option<Self> {
        let context = TOOL_LOOP_COST_TRACKING_CONTEXT
            .try_with(|context| {
                let context = context.as_ref()?;
                Some((context.tracker.clone()?, context.agent_alias.clone()))
            })
            .ok()
            .flatten();
        let leaf = current_budget_leaf();
        if context.is_none() && leaf.is_none() {
            return None;
        }
        let (tracker, alias) = match context {
            Some((tracker, alias)) => (Some(tracker), alias),
            None => (None, None),
        };
        Some(Self {
            tracker,
            alias,
            leaf,
            notice: BUDGET_NOTICE_SINK.try_with(Clone::clone).ok().flatten(),
        })
    }

    pub(crate) fn requires_single_post(&self, model: Option<&str>) -> bool {
        self.leaf
            .as_ref()
            .zip(model)
            .zip(self.tracker.as_ref())
            .is_some_and(|((leaf, model), tracker)| {
                tracker.has_provider_send_maximum(&leaf.provider_ref, model)
            })
    }

    pub(crate) fn check_wire(
        &self,
        adapter: &str,
        model: Option<&str>,
        single_post: bool,
    ) -> anyhow::Result<()> {
        let admit = |id| {
            self.check(
                adapter,
                model.unwrap_or(""),
                single_post && model.is_some(),
                id,
            )
        };
        match &self.leaf {
            Some(leaf) => leaf.admit_post(model, |id| admit(Some(id))),
            None => admit(None),
        }
    }

    pub(crate) fn observe_redirect(&self) {
        if let Some(leaf) = &self.leaf {
            leaf.observe_redirect();
        }
    }

    pub(crate) fn observe_rejected(&self, usage: crate::traits::TokenUsage) {
        if let Some(leaf) = &self.leaf {
            leaf.observe_rejected(usage);
        }
    }

    fn check(
        &self,
        adapter: &str,
        model: &str,
        single_send: bool,
        id: Option<Uuid>,
    ) -> anyhow::Result<()> {
        let provider = self
            .leaf
            .as_ref()
            .map_or(adapter, |leaf| leaf.provider_ref.as_str());
        let Some(tracker) = self.tracker.as_ref() else {
            return Ok(());
        };
        let decision =
            tracker.admit_provider_send(id, provider, model, single_send, self.alias.as_deref());
        if let Some(reason) = decision.risk {
            ::zeroclaw_log::record!(
                WARN,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                    .with_attrs(serde_json::json!({"reason": reason, "paused":decision.pause})),
                "provider_budget_admission"
            );
            if let Some(notice) = self.notice.as_ref() {
                notice.notify(reason);
            }
            if decision.pause {
                return Err(
                    TurnStop::fatal(TurnStopCode::BudgetExhausted, reason.message()).into(),
                );
            }
        }
        Ok(())
    }
}

pub(crate) fn check_opaque(
    provider: &dyn crate::traits::ModelProvider,
    model: &str,
) -> anyhow::Result<()> {
    if !provider.forwards_budget_admission()
        && let Some(budget) = SendBudget::capture()
    {
        let result = budget.check(
            provider.alias(),
            model,
            false,
            budget.leaf.as_ref().map(|leaf| leaf.id),
        );
        if result.is_err()
            && let Some(leaf) = &budget.leaf
        {
            leaf.refused();
        }
        result?;
    }
    Ok(())
}

/// Some providers start work as soon as their stream is constructed. Reserve
/// before calling them; their first accounting poll adopts this row identity.
pub(super) struct OpaqueStreamAdmission {
    pub(super) id: Uuid,
    tracker: Option<Arc<CostTracker>>,
}

impl OpaqueStreamAdmission {
    pub(super) fn prepare(
        provider: &dyn crate::traits::ModelProvider,
        model: &str,
    ) -> anyhow::Result<Option<Self>> {
        if provider.forwards_budget_admission() {
            return Ok(None);
        }
        let Some(mut budget) = SendBudget::capture() else {
            return Ok(None);
        };
        if !budget
            .tracker
            .as_ref()
            .is_some_and(|tracker| tracker.is_enabled())
        {
            return Ok(None);
        }
        // Stream construction can be nested inside a routing decorator.
        // Its accounting identity belongs to the decorator, not this stream.
        budget.leaf = None;
        let id = Uuid::new_v4();
        budget.check(provider.alias(), model, false, Some(id))?;
        Ok(Some(Self {
            id,
            tracker: budget.tracker,
        }))
    }

    pub(super) fn attach(mut self, lease: &super::accounting::AttemptLease) {
        lease.adopt_opaque_send(self.id);
        self.tracker = None;
    }
}

impl Drop for OpaqueStreamAdmission {
    fn drop(&mut self) {
        if let Some(tracker) = self.tracker.take() {
            tracker.abandon_unsettled_send(self.id);
        }
    }
}

pub(super) fn refused_stream<T: Send + 'static>(
    error: anyhow::Error,
) -> futures_util::stream::BoxStream<'static, crate::traits::StreamResult<T>> {
    use futures_util::StreamExt;
    // A routing wrapper receiving this local denial has no physical child.
    super::stream_as_dispatch_composite(
        futures_util::stream::once(async move {
            Err(crate::traits::StreamError::Terminal(
                error.into_boxed_dyn_error(),
            ))
        })
        .boxed(),
    )
}

/// Wait until the caller polls the physical stream before its worker sends
/// the request. Task-local scope is not inherited by the spawned worker.
pub(crate) fn activate_stream<T: Send + 'static>(
    activate: tokio::sync::oneshot::Sender<Option<SendBudget>>,
    stream: futures_util::stream::BoxStream<'static, T>,
) -> futures_util::stream::BoxStream<'static, T> {
    use futures_util::StreamExt;
    futures_util::stream::once(async move {
        let _ = activate.send(SendBudget::capture());
        stream
    })
    .flatten()
    .boxed()
}

#[cfg(test)]
mod tests;
