//! TUI token usage models and display formatting.

use std::fmt;
#[cfg(windows)]
use std::time::Duration;

#[cfg(windows)]
use crate::status::format_tokens_compact;
use codex_protocol::num_format::format_with_separators;
use serde::Deserialize;
use serde::Serialize;

const BASELINE_TOKENS: i64 = 12000;

#[cfg(windows)]
#[derive(Debug, Clone, Copy)]
pub(crate) struct TurnThroughput {
    output_tokens: i64,
    elapsed: Duration,
}

#[cfg(windows)]
impl TurnThroughput {
    pub(crate) fn new(output_tokens: i64, elapsed: Duration) -> Option<Self> {
        (output_tokens > 0 && !elapsed.is_zero()).then_some(Self {
            output_tokens,
            elapsed,
        })
    }
}

#[cfg(windows)]
impl fmt::Display for TurnThroughput {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "Avg {:.1} tok/s · {} out",
            self.output_tokens as f64 / self.elapsed.as_secs_f64(),
            format_tokens_compact(self.output_tokens)
        )
    }
}

#[cfg(windows)]
#[derive(Debug)]
struct ActiveTurnThroughput {
    turn_id: String,
    baseline_output_tokens: Option<i64>,
    output_tokens: i64,
}

#[cfg(windows)]
#[derive(Debug, Default)]
pub(crate) struct TurnThroughputState {
    active: Option<ActiveTurnThroughput>,
}

#[cfg(windows)]
impl TurnThroughputState {
    pub(crate) fn start(&mut self, turn_id: String, baseline_output_tokens: Option<i64>) {
        self.active = Some(ActiveTurnThroughput {
            turn_id,
            baseline_output_tokens: baseline_output_tokens.map(|tokens| tokens.max(0)),
            output_tokens: 0,
        });
    }

    pub(crate) fn update(
        &mut self,
        turn_id: &str,
        total_output_tokens: i64,
        last_output_tokens: i64,
    ) -> Option<i64> {
        let active = self
            .active
            .as_mut()
            .filter(|active| active.turn_id == turn_id)?;
        let total_output_tokens = total_output_tokens.max(0);
        let baseline_output_tokens = *active
            .baseline_output_tokens
            .get_or_insert_with(|| total_output_tokens.saturating_sub(last_output_tokens.max(0)));
        active.output_tokens = total_output_tokens
            .saturating_sub(baseline_output_tokens)
            .max(0);
        Some(active.output_tokens)
    }

    pub(crate) fn summary(&self, turn_id: &str, elapsed: Duration) -> Option<TurnThroughput> {
        self.active
            .as_ref()
            .filter(|active| active.turn_id == turn_id)
            .and_then(|active| TurnThroughput::new(active.output_tokens, elapsed))
    }

    pub(crate) fn clear(&mut self) {
        self.active = None;
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TokenUsage {
    pub input_tokens: i64,
    pub cached_input_tokens: i64,
    #[serde(default)]
    pub cache_write_input_tokens: i64,
    pub output_tokens: i64,
    pub reasoning_output_tokens: i64,
    pub total_tokens: i64,
}

impl From<codex_app_server_protocol::TokenUsageBreakdown> for TokenUsage {
    fn from(usage: codex_app_server_protocol::TokenUsageBreakdown) -> Self {
        Self {
            input_tokens: usage.input_tokens,
            cached_input_tokens: usage.cached_input_tokens,
            cache_write_input_tokens: usage.cache_write_input_tokens,
            output_tokens: usage.output_tokens,
            reasoning_output_tokens: usage.reasoning_output_tokens,
            total_tokens: usage.total_tokens,
        }
    }
}

impl TokenUsage {
    pub fn is_zero(&self) -> bool {
        self.total_tokens == 0
    }

    pub(crate) fn cached_input(&self) -> i64 {
        self.cached_input_tokens.max(0)
    }

    pub(crate) fn non_cached_input(&self) -> i64 {
        (self.input_tokens - self.cached_input()).max(0)
    }

    pub(crate) fn blended_total(&self) -> i64 {
        (self.non_cached_input() + self.output_tokens.max(0)).max(0)
    }

    /// Returns the raw `total_tokens` value. For `last_token_usage`, this is the latest active
    /// context size; for `total_token_usage`, this is the accumulated session total.
    pub(crate) fn tokens_in_context_window(&self) -> i64 {
        self.total_tokens
    }

    pub(crate) fn percent_of_context_window_remaining(&self, context_window: i64) -> i64 {
        if context_window <= BASELINE_TOKENS {
            return 0;
        }
        let effective_window = context_window - BASELINE_TOKENS;
        let used = (self.tokens_in_context_window() - BASELINE_TOKENS).max(0);
        let remaining = (effective_window - used).max(0);
        ((remaining as f64 / effective_window as f64) * 100.0)
            .clamp(0.0, 100.0)
            .round() as i64
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct TokenUsageInfo {
    pub(crate) total_token_usage: TokenUsage,
    pub(crate) last_token_usage: TokenUsage,
    pub(crate) model_context_window: Option<i64>,
}

impl fmt::Display for TokenUsage {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "Token usage: total={} input={}{} output={}{}",
            format_with_separators(self.blended_total()),
            format_with_separators(self.non_cached_input()),
            if self.cached_input() > 0 {
                format!(
                    " (+ {} cached)",
                    format_with_separators(self.cached_input())
                )
            } else {
                String::new()
            },
            format_with_separators(self.output_tokens),
            if self.reasoning_output_tokens > 0 {
                format!(
                    " (reasoning {})",
                    format_with_separators(self.reasoning_output_tokens)
                )
            } else {
                String::new()
            }
        )
    }
}
