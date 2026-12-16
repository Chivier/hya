//! Session-level token usage fold keyed by serving model and purpose.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::domain::message::{TokenUsage, UsagePurpose};
use crate::domain::model::ModelRef;

/// Model key used for legacy usage predating per-round attribution.
pub const UNATTRIBUTED_MODEL: &str = "unattributed";

pub_struct! {
    /// Recorded USD total. Unpriced calls contribute no amount and make it partial.
    #[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
    CostTotal {
        /// Sum of priced calls, absent if none were priced.
        #[serde(default, skip_serializing_if = "Option::is_none")] amount: Option<f64>,
        /// Whether at least one call was unpriced.
        #[serde(default)] partial: bool,
    };
    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)] #[serde(default)]
    UsageTotals { input: u64, cache_read: u64, cache_write: u64, output: u64, reasoning: u64, reasoning_unknown_output: u64, rounds: u64 };
    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
    OutputSplit { thinking: u64, visible: u64, unknown: u64 };
    #[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
    SessionUsage {
        #[serde(default, skip_serializing_if = "BTreeMap::is_empty")] by_model: BTreeMap<ModelRef, UsageTotals>,
        #[serde(default, skip_serializing_if = "BTreeMap::is_empty")] by_purpose: BTreeMap<UsagePurpose, UsageTotals>,
    };
    #[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
    MessageUsage { model: ModelRef, tokens: TokenUsage, rounds: u32, #[serde(default)] last_round: TokenUsage };
}

impl CostTotal {
    /// True if there were neither priced nor unpriced calls.
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.amount.is_none() && !self.partial
    }

    /// Add the recorded amount of a single call.
    pub fn record(&mut self, amount: Option<f64>) {
        self.merge(Self {
            amount,
            partial: amount.is_none(),
        });
    }

    /// Combine independently folded totals without treating unknown prices as zero.
    pub fn merge(&mut self, other: Self) {
        if let Some(amount) = other.amount {
            self.amount = Some(self.amount.unwrap_or_default() + amount);
        }
        self.partial |= other.partial;
    }
}

impl OutputSplit {
    /// Thinking output, or `None` when any contributing call's split is unknown.
    #[must_use]
    pub fn thinking_exact(self) -> Option<u64> {
        (self.unknown == 0).then_some(self.thinking)
    }
    /// Visible output, or `None` when any contributing call's split is unknown.
    #[must_use]
    pub fn visible_exact(self) -> Option<u64> {
        (self.unknown == 0).then_some(self.visible)
    }
}

impl UsageTotals {
    /// Fold one attributed provider call.
    pub fn add_round(&mut self, t: &TokenUsage) {
        let (r, ru) = if t.reasoning_unknown {
            (0, t.output)
        } else {
            (t.reasoning.min(t.output), 0)
        };
        self.merge(&Self {
            input: t.input,
            cache_read: t.cache_read,
            cache_write: t.cache_write,
            output: t.output,
            reasoning: r,
            reasoning_unknown_output: ru,
            rounds: 1,
        });
    }
    /// Add another total.
    pub fn merge(&mut self, o: &Self) {
        macro_rules! add { ($($f:ident),+) => { $(self.$f = self.$f.saturating_add(o.$f);)+ }; }
        add!(
            input,
            cache_read,
            cache_write,
            output,
            reasoning,
            reasoning_unknown_output,
            rounds
        );
    }
    /// Whole prompt: `input + cache_read + cache_write`.
    #[must_use]
    pub fn prompt(&self) -> u64 {
        self.input
            .saturating_add(self.cache_read)
            .saturating_add(self.cache_write)
    }
    /// Split `output` into thinking, visible, and unknown-split tokens.
    #[must_use]
    pub fn output_split(&self) -> OutputSplit {
        let known = self.output.saturating_sub(self.reasoning_unknown_output);
        let thinking = self.reasoning.min(known);
        OutputSplit {
            thinking,
            visible: known - thinking,
            unknown: self.output - known,
        }
    }
}

impl SessionUsage {
    /// True when no usage has been folded.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.by_model.is_empty() && self.by_purpose.is_empty()
    }
    /// Fold one attributed provider call.
    pub fn record(&mut self, model: &ModelRef, purpose: UsagePurpose, tokens: &TokenUsage) {
        self.by_model
            .entry(model.clone())
            .or_default()
            .add_round(tokens);
        self.by_purpose
            .entry(purpose)
            .or_default()
            .add_round(tokens);
    }
    /// Grand total over every model.
    #[must_use]
    pub fn total(&self) -> UsageTotals {
        let mut t = UsageTotals::default();
        self.by_model.values().for_each(|v| t.merge(v));
        t
    }
    /// Add another session's fold into this one.
    pub fn merge(&mut self, other: &Self) {
        for (m, v) in &other.by_model {
            self.by_model.entry(m.clone()).or_default().merge(v);
        }
        for (p, v) in &other.by_purpose {
            self.by_purpose.entry(*p).or_default().merge(v);
        }
    }
}

impl MessageUsage {
    /// Start from the message's first recorded round.
    #[must_use]
    pub fn first(model: &ModelRef, tokens: &TokenUsage) -> Self {
        Self {
            model: model.clone(),
            tokens: *tokens,
            rounds: 1,
            last_round: *tokens,
        }
    }
    /// Add a later round; the latest round's model wins.
    pub fn add(&mut self, model: &ModelRef, tokens: &TokenUsage) {
        self.model = model.clone();
        self.tokens.add(*tokens);
        self.rounds = self.rounds.saturating_add(1);
        self.last_round = *tokens;
    }
}
