//! Token accounting: local token estimation and reported-usage reconciliation.

use serde_json::Value;

use crate::domain::context::{
    COMPACT_CONTEXT_MARKER, ReasoningReplayPolicy as Policy, ToolImageReplay, current_turn_start,
    same_model_id, tool_attachment_limit_notice, tool_result_text,
};
pub use crate::domain::tokens::{TokenAccountingMode, TokenSource};
use crate::domain::{Message, ModelRef, Part, ToolPartState, ToolSchema};

/// Counts tokens for a text fragment.
pub trait Tokenizer: Send + Sync {
    /// Stable tokenizer name.
    fn name(&self) -> &str;
    /// Estimated token count for `text`.
    fn count_text(&self, text: &str) -> usize;
}

const IMAGE_TOKENS: usize = 5_000;

/// Structure-aware token estimator calibrated against `o200k_base`.
#[derive(Clone, Copy, Debug, Default)]
pub struct CalibratedTokenizer;

impl Tokenizer for CalibratedTokenizer {
    fn name(&self) -> &str {
        "calibrated"
    }
    fn count_text(&self, text: &str) -> usize {
        let (b, mut i, mut s16) = (text.as_bytes(), 0usize, 0u64);
        let skip = |i: &mut usize, pred: fn(u8) -> bool| {
            let s = *i;
            while *i < b.len() && pred(b[*i]) {
                *i += 1;
            }
            *i - s
        };
        while i < b.len() {
            match b[i] {
                c if c.is_ascii_alphanumeric() => {
                    let (start, mut dig, mut chg) = (i, 0u64, 0u64);
                    while i < b.len() && b[i].is_ascii_alphanumeric() {
                        dig += u64::from(b[i].is_ascii_digit());
                        if i - start >= 2
                            && b[i].is_ascii_alphabetic()
                            && b[i - 1].is_ascii_alphabetic()
                        {
                            chg += u64::from(
                                b[i].is_ascii_uppercase() != b[i - 1].is_ascii_uppercase(),
                            );
                        }
                        i += 1;
                    }
                    let run = (i - start) as u64;
                    s16 += if dig == run {
                        11 + 6 * run
                    } else {
                        15 + run.min(12).saturating_sub(4)
                            + 8 * run.saturating_sub(12)
                            + 7 * dig
                            + 5 * chg
                    };
                }
                b'\n' => {
                    i += 1;
                    skip(&mut i, |c| matches!(c, b'\n' | b'\t' | b' '));
                    s16 += 9;
                }
                b' ' | b'\t' => {
                    if skip(&mut i, |c| matches!(c, b' ' | b'\t')) > 1 {
                        s16 += 15;
                    }
                }
                c if c.is_ascii() => {
                    skip(&mut i, |c| {
                        c.is_ascii()
                            && !c.is_ascii_alphanumeric()
                            && !matches!(c, b'\n' | b'\t' | b' ')
                    });
                    s16 += 15;
                }
                _ => {
                    let Some(ch) = text.get(i..).unwrap_or_default().chars().next() else {
                        break;
                    };
                    s16 += if ch as u32 >= 0x2E80 { 13 } else { 17 };
                    i += ch.len_utf8();
                }
            }
        }
        usize::try_from((s16 + 8) / 16).unwrap_or(usize::MAX)
    }
}

pub_struct! {
    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    TokenCount { tokens: usize, source: TokenSource };
}

/// Decides which token count to believe for a route, and estimates the rest.
#[derive(Clone)]
pub struct TokenAccounting {
    mode: TokenAccountingMode,
    tokenizer: CalibratedTokenizer,
    sends_tool_images: bool,
    target: Option<ModelRef>,
}
impl Default for TokenAccounting {
    fn default() -> Self {
        Self::new(TokenAccountingMode::default())
    }
}
impl std::fmt::Debug for TokenAccounting {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TokenAccounting")
            .field("mode", &self.mode)
            .field("tokenizer", &self.tokenizer.name())
            .finish()
    }
}

impl TokenAccounting {
    /// Accounting in `mode` backed by [`CalibratedTokenizer`].
    #[must_use]
    pub fn new(mode: TokenAccountingMode) -> Self {
        Self {
            mode,
            tokenizer: CalibratedTokenizer,
            sends_tool_images: true,
            target: None,
        }
    }
    /// Estimate tool results using the route's image-attachment capability.
    #[must_use]
    pub fn with_tool_images(&self, sends_tool_images: bool) -> Self {
        Self {
            sends_tool_images,
            ..self.clone()
        }
    }
    /// Estimate a request to `model`. Signed thinking from another model is
    /// not counted, because the encoder does not send it.
    #[must_use]
    pub fn for_model(&self, model: &ModelRef) -> Self {
        Self {
            target: Some(model.clone()),
            ..self.clone()
        }
    }
    /// Configured mode.
    #[must_use]
    pub const fn mode(&self) -> TokenAccountingMode {
        self.mode
    }
    /// Backing tokenizer.
    #[must_use]
    pub fn tokenizer(&self) -> &dyn Tokenizer {
        &self.tokenizer
    }
    /// Estimated tokens for `msgs` with route reasoning replay `pol`.
    #[must_use]
    pub fn estimate_with_reasoning_policy(&self, msgs: &[Message], pol: Policy) -> usize {
        self.est_range(msgs, 0..msgs.len(), Some(pol))
    }
    /// Estimated tokens for `msgs`, counting every reasoning part.
    #[must_use]
    pub fn estimate(&self, msgs: &[Message]) -> usize {
        self.est_range(msgs, 0..msgs.len(), None)
    }
    /// Estimate a composed request from messages, system instructions, and tool schemas.
    #[must_use]
    pub fn estimate_request(
        &self,
        msgs: &[Message],
        sys: Option<&str>,
        tools: &[ToolSchema],
        pol: Policy,
    ) -> usize {
        self.estimate_with_reasoning_policy(msgs, pol)
            + sys.map_or(0, |s| self.ct(s))
            + tools
                .iter()
                .map(|t| {
                    self.ct(t.name.as_str()) + self.ct(&t.description) + self.json(&t.input_schema)
                })
                .sum::<usize>()
    }
    /// Best available window occupancy for `msgs`.
    #[must_use]
    pub fn tokens_in_use(&self, msgs: &[Message], rep: bool) -> TokenCount {
        self.in_use(msgs, rep, None, false)
    }
    /// [`Self::tokens_in_use`] for a known route reasoning replay policy.
    #[must_use]
    pub fn tokens_in_use_with_reasoning_policy(
        &self,
        msgs: &[Message],
        rep: bool,
        pol: Policy,
    ) -> TokenCount {
        self.in_use(msgs, rep, Some(pol), false)
    }

    /// Message tokens used for context pressure. In automatic mode a
    /// plausible provider count may raise, but never lower, the estimate.
    #[must_use]
    pub fn pressure_tokens(&self, msgs: &[Message], rep: bool, pol: Policy) -> usize {
        self.in_use(msgs, rep, Some(pol), true).tokens
    }

    fn ct(&self, s: &str) -> usize {
        self.tokenizer.count_text(s)
    }
    fn json(&self, v: &Value) -> usize {
        v.as_str()
            .map_or_else(|| self.ct(&v.to_string()), |t| self.ct(t))
    }
    fn opt_json(&self, v: &Option<Value>) -> usize {
        v.as_ref().map_or(0, |x| self.json(x))
    }

    fn est_range(&self, msgs: &[Message], r: std::ops::Range<usize>, pol: Option<Policy>) -> usize {
        if r.is_empty() {
            return 0;
        }
        let turn = if pol == Some(Policy::SignedCurrentTurn) {
            current_turn_start(msgs)
        } else {
            None
        };
        let img = ToolImageReplay::new(msgs, self.sends_tool_images);
        let slice = msgs.get(r.clone()).unwrap_or_default();
        // Tool batches of a single assistant message share one measured
        // reasoning total, stored on the tail. Visit it first and consume
        // that total once across adjacent rows, keeping original indexes.
        let mut assistant = None;
        let mut reasoning = None;
        slice
            .iter()
            .zip(r)
            .rev()
            .map(|(m, idx)| {
                let mut unsent_thinking = false;
                let parts = match m {
                    Message::System { content, .. } => {
                        assistant = None;
                        return self.ct(content);
                    }
                    Message::User { parts, .. } => {
                        assistant = None;
                        reasoning = None;
                        parts
                    }
                    Message::Assistant {
                        id,
                        model,
                        parts,
                        tokens,
                        ..
                    } => {
                        unsent_thinking = pol == Some(Policy::SignedCurrentTurn)
                            && self
                                .target
                                .as_ref()
                                .is_some_and(|target| !same_model_id(model, target));
                        if assistant != Some(*id) {
                            assistant = Some(*id);
                            reasoning = tokens
                                .filter(|t| {
                                    self.mode != TokenAccountingMode::Estimate
                                        && !t.reasoning_unknown
                                        && t.reasoning > 0
                                })
                                .and_then(|t| usize::try_from(t.reasoning).ok());
                        }
                        parts
                    }
                };
                parts
                    .iter()
                    .map(|p| match (p, pol) {
                        (Part::Reasoning { .. }, _) if unsent_thinking => 0,
                        (Part::Reasoning { .. }, Some(pl)) if !pl.replays(turn, idx, p) => 0,
                        (
                            Part::Reasoning {
                                provider_data: Some(data),
                                ..
                            },
                            Some(Policy::ProviderData),
                        ) => self.provider_data_tokens(data, &mut reasoning),
                        _ => self.est_part(p, &img),
                    })
                    .sum()
            })
            .sum()
    }

    fn provider_data_tokens(&self, data: &Value, reasoning: &mut Option<usize>) -> usize {
        if let Some(total) = reasoning
            && let Some(fields) = data.as_object()
            && data["type"] == "reasoning"
            && data["encrypted_content"]
                .as_str()
                .is_some_and(|s| !s.is_empty())
        {
            // The provider meters reasoning for the whole message. Count it once
            // across encrypted items, retaining the cost of their visible metadata.
            let metadata = fields
                .iter()
                .filter(|(key, _)| *key != "encrypted_content")
                .map(|(key, value)| self.ct(key) + self.json(value))
                .sum();
            return std::mem::take(total).saturating_add(metadata);
        }
        self.json(data)
    }

    fn in_use(
        &self,
        msgs: &[Message],
        rep: bool,
        pol: Option<Policy>,
        floor_at_estimate: bool,
    ) -> TokenCount {
        let estimate = || TokenCount {
            tokens: self.est_range(msgs, 0..msgs.len(), pol),
            source: TokenSource::Estimate,
        };
        if self.mode == TokenAccountingMode::Estimate
            || (self.mode == TokenAccountingMode::Auto && !rep)
        {
            return estimate();
        }
        let marker = msgs.iter().enumerate().rev().find_map(|(i, m)| match m {
            Message::System { id, content } if content.starts_with(COMPACT_CONTEXT_MARKER) => {
                Some((i, *id))
            }
            _ => None,
        });
        let start = marker.map_or(0, |(i, _)| i + 1);
        let anchor = msgs[start..].iter().enumerate().rev().find_map(|(i, m)| {
            let Message::Assistant {
                id,
                last_round,
                tokens,
                ..
            } = m
            else {
                return None;
            };
            // The transcript supplies round usage scoped to the active context. For
            // legacy finish totals, only trust messages created after compaction.
            let usage = last_round.as_ref().or_else(|| {
                tokens
                    .as_ref()
                    .filter(|_| marker.is_none_or(|(_, marker)| *id > marker))
            })?;
            (!usage.is_zero()).then(|| {
                (
                    start + i,
                    usize::try_from(usage.prompt()).unwrap_or(usize::MAX),
                )
            })
        });
        let Some((idx, reported)) = anchor else {
            return estimate();
        };
        let tail = self.est_range(msgs, idx + 1..msgs.len(), pol);
        let prov = TokenCount {
            tokens: reported.saturating_add(tail),
            source: TokenSource::Provider,
        };
        if self.mode == TokenAccountingMode::Provider {
            return prov;
        }
        let prefix = self.est_range(msgs, 0..idx + 1, pol);
        let plausible = prefix == 0 || (0.5..=2.0).contains(&(reported as f64 / prefix as f64));
        if plausible && !floor_at_estimate {
            return prov;
        }
        // Prefix and tail were measured against the same transcript (image
        // cursor and turn start included). Encrypted reasoning shared by two
        // batches of the same assistant is the one non-additive boundary.
        let local = if pol == Some(Policy::ProviderData)
            && matches!((&msgs[idx], msgs.get(idx + 1)),
                (Message::Assistant { id: a, .. }, Some(Message::Assistant { id: b, .. })) if a == b)
        {
            estimate()
        } else {
            TokenCount {
                tokens: prefix.saturating_add(tail),
                source: TokenSource::Estimate,
            }
        };
        if plausible && prov.tokens >= local.tokens {
            prov
        } else {
            local
        }
    }

    fn est_part(&self, part: &Part, img: &ToolImageReplay<'_>) -> usize {
        match part {
            Part::Reasoning {
                text,
                provider_data,
                ..
            } => self.ct(text) + self.opt_json(provider_data),
            Part::Text { text, .. } => self.ct(text),
            Part::Media { media_type, .. }
                if media_type
                    .get(..6)
                    .is_some_and(|p| p.eq_ignore_ascii_case("image/")) =>
            {
                IMAGE_TOKENS
            }
            Part::Media { data, .. } => data.len() / 4,
            Part::Tool {
                id, name, state, ..
            } => {
                let extra = match state {
                    ToolPartState::Pending { input } | ToolPartState::Running { input } => {
                        self.json(input)
                    }
                    ToolPartState::Completed { input, output, .. } => {
                        let atts: usize = img
                            .attachments(id, output, |_, _| true)
                            .map(|(_, _, n)| n.map_or(IMAGE_TOKENS, |s| self.ct(&s)))
                            .sum();
                        let lim = tool_attachment_limit_notice(output).map_or(0, |t| self.ct(t));
                        self.json(input) + self.ct(&tool_result_text(output)) + atts + lim
                    }
                    ToolPartState::Error {
                        input,
                        message,
                        value,
                    } => self.json(input) + self.ct(message) + self.opt_json(value),
                };
                self.ct(name.as_str()) + extra
            }
        }
    }
}
