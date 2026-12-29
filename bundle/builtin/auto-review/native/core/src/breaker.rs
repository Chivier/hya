//! Per-turn circuit breaker (thresholds adapted from Codex).

use std::collections::VecDeque;

use serde::{Deserialize, Serialize};

/// Consecutive completed denials that interrupt the turn.
pub const CONSECUTIVE_DENIALS: u32 = 3;
/// Denials within the recent window that interrupt the turn.
pub const RECENT_DENIALS: usize = 10;
/// Size of the recent window.
pub const WINDOW: usize = 50;
/// Consecutive review failures that interrupt the turn (Hya extension).
pub const CONSECUTIVE_FAILURES: u32 = 3;

/// One settled review attempt.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BreakerInput {
    /// The review completed and allowed.
    Allowed,
    /// The review completed and denied.
    Denied,
    /// The review failed or timed out.
    Failed,
}

/// Why the breaker tripped.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "kind")]
pub enum Trip {
    /// Too many denials.
    DenialLimit {
        /// Consecutive denials at the trip.
        consecutive: u32,
        /// Denials in the recent window at the trip.
        recent: usize,
    },
    /// Too many consecutive review failures.
    FailureLimit {
        /// Consecutive failures at the trip.
        consecutive: u32,
    },
}

/// Breaker state for one turn. Fast-path and human-only calls never enter it.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Breaker {
    /// Consecutive completed denials.
    pub consecutive_denials: u32,
    /// Consecutive review failures.
    pub consecutive_failures: u32,
    /// Recent completed outcomes, `true` for a denial.
    pub window: VecDeque<bool>,
    /// Set once the turn was interrupted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tripped: Option<Trip>,
}

impl Breaker {
    /// Fold one settled attempt. Returns the trip when this attempt caused it.
    pub fn apply(&mut self, input: BreakerInput) -> Option<Trip> {
        if self.tripped.is_some() {
            return None;
        }
        let denied = input == BreakerInput::Denied;
        match input {
            BreakerInput::Allowed => {
                self.consecutive_denials = 0;
                self.consecutive_failures = 0;
            }
            BreakerInput::Denied => {
                self.consecutive_denials += 1;
                self.consecutive_failures = 0;
            }
            BreakerInput::Failed => {
                self.consecutive_denials = 0;
                self.consecutive_failures += 1;
            }
        }
        self.window.push_back(denied);
        while self.window.len() > WINDOW {
            self.window.pop_front();
        }
        let recent = self.window.iter().filter(|d| **d).count();
        let trip = if denied
            && (self.consecutive_denials >= CONSECUTIVE_DENIALS || recent >= RECENT_DENIALS)
        {
            Some(Trip::DenialLimit {
                consecutive: self.consecutive_denials,
                recent,
            })
        } else if self.consecutive_failures >= CONSECUTIVE_FAILURES {
            Some(Trip::FailureLimit {
                consecutive: self.consecutive_failures,
            })
        } else {
            None
        };
        self.tripped = trip;
        trip
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use BreakerInput::*;

    #[test]
    fn three_consecutive_denials_trip_once() {
        let mut b = Breaker::default();
        assert_eq!(b.apply(Denied), None);
        assert_eq!(b.apply(Denied), None);
        assert_eq!(
            b.apply(Denied),
            Some(Trip::DenialLimit {
                consecutive: 3,
                recent: 3
            })
        );
        assert_eq!(b.apply(Denied), None, "a tripped turn never trips again");
    }

    #[test]
    fn allows_and_failures_reset_denial_streaks() {
        let mut b = Breaker::default();
        for _ in 0..4 {
            b.apply(Denied);
            b.apply(Denied);
            b.apply(Allowed);
        }
        assert_eq!(b.apply(Denied), None);
        assert_eq!(b.apply(Failed), None);
        assert_eq!(
            b.apply(Denied),
            Some(Trip::DenialLimit {
                consecutive: 1,
                recent: 10
            })
        );
    }

    #[test]
    fn failures_trip_separately() {
        let mut b = Breaker::default();
        b.apply(Failed);
        b.apply(Failed);
        assert_eq!(b.apply(Failed), Some(Trip::FailureLimit { consecutive: 3 }));
    }
}
