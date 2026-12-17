//! A model round that failed with a retryable provider error and will be sent
//! again after a wait. Clients show it, so a turn waiting on retries does not
//! look stuck.
use hya_domain::domain::{Event, MessageId, SessionId};
use serde_json::{Value, json};
use std::time::Duration;

/// `Event::Extension` bundle of events the engine emits itself.
pub const BUNDLE: &str = "hya/engine";
/// `Event::Extension` kind of a scheduled round retry.
pub const KIND: &str = "round_retry";
// Provider errors can carry whole response bodies.
const MAX_ERROR_CHARS: usize = 500;

/// Payload of a `hya/engine` `round_retry` extension event.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RoundRetry {
    /// Assistant message whose round is sent again.
    pub message: String,
    /// 1-based number of this retry within the turn.
    pub attempt: u32,
    /// Retries the turn may make in total.
    pub max_attempts: u32,
    /// How long the engine waits before sending the round again.
    pub wait: Duration,
    /// The provider error that failed the round.
    pub error: String,
}

impl RoundRetry {
    /// A retry of `message`'s round after `error`.
    #[must_use]
    pub fn new(
        message: MessageId,
        attempt: u32,
        max_attempts: u32,
        wait: Duration,
        error: &str,
    ) -> Self {
        let error = match error.char_indices().nth(MAX_ERROR_CHARS) {
            Some((end, _)) => format!("{}…", &error[..end]),
            None => error.to_owned(),
        };
        Self {
            message: message.to_string(),
            attempt,
            max_attempts,
            wait,
            error,
        }
    }

    /// The extension event that records this retry.
    #[must_use]
    pub fn event(&self, session: SessionId) -> Event {
        Event::Extension {
            session,
            bundle: BUNDLE.into(),
            kind: KIND.into(),
            payload: json!({
                "message": self.message,
                "attempt": self.attempt,
                "max_attempts": self.max_attempts,
                "wait_ms": u64::try_from(self.wait.as_millis()).unwrap_or(u64::MAX),
                "error": self.error,
            }),
        }
    }

    /// Reads a retry from an extension event. Numbers may arrive as floats
    /// after a protobuf `Value` round trip.
    #[must_use]
    pub fn parse(bundle: &str, kind: &str, payload: &Value) -> Option<Self> {
        if bundle != BUNDLE || kind != KIND {
            return None;
        }
        let num = |k: &str| {
            let v = payload.get(k)?;
            v.as_u64().or_else(|| {
                v.as_f64()
                    .filter(|f| f.is_finite() && *f >= 0.0)
                    .map(|f| f as u64)
            })
        };
        let text = |k: &str| payload.get(k).and_then(Value::as_str).map(str::to_owned);
        Some(Self {
            message: text("message")?,
            attempt: u32::try_from(num("attempt")?).ok()?,
            max_attempts: u32::try_from(num("max_attempts")?).ok()?,
            wait: Duration::from_millis(num("wait_ms")?),
            error: text("error").unwrap_or_default(),
        })
    }

    /// One user-facing line, without the error.
    #[must_use]
    pub fn summary(&self) -> String {
        let s = self.wait.as_secs();
        let wait = if s >= 60 && s.is_multiple_of(60) {
            format!("{}m", s / 60)
        } else {
            format!("{s}s")
        };
        format!(
            "Model request failed; retrying in {wait} (attempt {} of {})",
            self.attempt, self.max_attempts
        )
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn round_trips_through_float_payloads_and_truncates_errors() {
        let (session, message) = (SessionId::new(), MessageId::new());
        let long = "x".repeat(MAX_ERROR_CHARS + 10);
        let r = RoundRetry::new(message, 2, 8, Duration::from_secs(10), &long);
        assert_eq!(r.error.chars().count(), MAX_ERROR_CHARS + 1);
        let Event::Extension {
            bundle,
            kind,
            payload,
            ..
        } = r.event(session)
        else {
            unreachable!()
        };
        assert_eq!(
            RoundRetry::parse(&bundle, &kind, &payload).as_ref(),
            Some(&r)
        );
        let mut floats = payload.clone();
        for k in ["attempt", "max_attempts", "wait_ms"] {
            floats[k] = json!(floats[k].as_f64().unwrap());
        }
        assert_eq!(RoundRetry::parse(&bundle, &kind, &floats), Some(r.clone()));
        assert_eq!(RoundRetry::parse("hya/compaction", &kind, &payload), None);
        assert_eq!(
            r.summary(),
            "Model request failed; retrying in 10s (attempt 2 of 8)"
        );
        let r = RoundRetry::new(MessageId::new(), 5, 8, Duration::from_secs(60), "e");
        assert!(r.summary().contains("retrying in 1m (attempt 5 of 8)"));
    }
}
