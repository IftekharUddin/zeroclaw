//! Convert one physical dispatch leaf into the durable ledger's numeric
//! contribution and its evidence. The caller supplies its existing rate lookup.

use super::{AccountedAttempt, AttemptUsageOutcome};
use crate::traits::TokenUsage;
use zeroclaw_config::cost::{
    AttemptEvidence, CostSource, TokenPresence, TokenUsage as LedgerUsage, UsageStatus,
};

impl AccountedAttempt {
    pub fn into_ledger_usage(
        self,
        turn_id: Option<String>,
        accepted: bool,
        estimate: impl FnOnce(&str, &str, &TokenUsage) -> Option<LedgerUsage>,
    ) -> (LedgerUsage, AttemptEvidence) {
        let observed = self.outcome.observation().cloned().unwrap_or_default();
        let charge = observed
            .reported_cost_usd
            .filter(|v| v.is_finite() && *v >= 0.0);
        let cache_read = observed.cached_input_tokens.unwrap_or(0);
        let cache_write = observed.cache_creation_input_tokens.unwrap_or(0);
        let cache_total = cache_read.checked_add(cache_write);
        let input = observed.input_tokens.unwrap_or(0);
        let output = observed.output_tokens.unwrap_or(0);
        let invalid = cache_total.is_none_or(|n| observed.input_tokens.is_some_and(|i| n > i))
            || input.checked_add(output).is_none();
        let usage_status = if matches!(self.outcome, AttemptUsageOutcome::OutcomeUnknown { .. }) {
            UsageStatus::OutcomeUnknown
        } else if invalid {
            UsageStatus::Invalid
        } else {
            match (observed.input_tokens, observed.output_tokens) {
                (Some(_), Some(_)) => UsageStatus::Complete,
                (None, None)
                    if observed.cached_input_tokens.is_none()
                        && observed.cache_creation_input_tokens.is_none() =>
                {
                    UsageStatus::Missing
                }
                _ => UsageStatus::Partial,
            }
        };
        // Conflicting token counts cannot safely enter the numeric rollups.
        // The independent monetary observation remains usable.
        let measured = if invalid {
            TokenUsage::default()
        } else {
            observed
        };
        let mut priced = measured.clone();
        // Reads and writes are disjoint subsets of input. When only cache usage
        // was reported we can price that lower bound without inventing input.
        if priced.input_tokens.is_none() && cache_total.is_some_and(|n| n > 0) && !invalid {
            priced.input_tokens = cache_total;
        }
        let estimate = if charge.is_none() && !invalid {
            estimate(&self.provider_ref, &self.model, &priced)
        } else {
            None
        };
        let cost_source = if charge.is_some() {
            CostSource::ProviderReported
        } else if usage_status == UsageStatus::Complete
            && measured.input_tokens == Some(0)
            && measured.output_tokens == Some(0)
        {
            CostSource::Estimated
        } else {
            match &estimate {
                Some(e) if e.pricing_available && usage_status == UsageStatus::Complete => {
                    CostSource::Estimated
                }
                Some(e) if e.total_tokens > e.unpriced_tokens => CostSource::PartialEstimate,
                _ => CostSource::Unknown,
            }
        };
        let input = measured.input_tokens.unwrap_or(0);
        let output = measured.output_tokens.unwrap_or(0);
        let usage = LedgerUsage {
            model: self.model,
            input_tokens: input,
            output_tokens: output,
            cached_input_tokens: measured.cached_input_tokens.unwrap_or(0),
            cache_creation_input_tokens: measured.cache_creation_input_tokens.unwrap_or(0),
            total_tokens: input.saturating_add(output),
            cost_usd: charge
                .or_else(|| estimate.as_ref().map(|e| e.cost_usd))
                .unwrap_or(0.0),
            unpriced_tokens: estimate.as_ref().map_or(0, |e| e.unpriced_tokens),
            pricing_available: matches!(
                cost_source,
                CostSource::ProviderReported | CostSource::Estimated
            ),
            timestamp: self.occurred_at,
        };
        let evidence = AttemptEvidence {
            turn_id,
            call_id: self.call_id.to_string(),
            attempt_ordinal: self.attempt_ordinal,
            provider_ref: self.provider_ref,
            accepted,
            usage_status,
            cost_source,
            observed: TokenPresence::from(&measured),
        };
        (usage, evidence)
    }
}
