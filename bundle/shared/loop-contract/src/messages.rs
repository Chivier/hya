//! Business types for independent Loop verifier, planner and stop decisions.
use crate::codec::{Error, Reader, Writer};

/// Target and transcript for the verifier or stop decision.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Input {
    /// Objective set by the caller.
    pub target: String,
    /// Complete transcript to review.
    pub transcript: String,
}

impl Input {
    /// Encode borrowed text directly into a single buffer.
    pub fn encode_parts(target: &str, transcript: &str) -> Result<Vec<u8>, Error> {
        let len = target
            .len()
            .saturating_add(transcript.len())
            .saturating_add(4);
        let mut w = Writer::new(len)?;
        w.text(target)?;
        w.text(transcript)?;
        Ok(w.finish())
    }

    /// Encode the request without truncating its text.
    pub fn encode(&self) -> Result<Vec<u8>, Error> {
        Self::encode_parts(&self.target, &self.transcript)
    }

    fn fields(bytes: &[u8]) -> Result<(&str, &str), Error> {
        Reader::decode(bytes, |r| Ok((r.text()?, r.text()?)))
    }

    /// Check both fields in place without allocating.
    pub fn validate(bytes: &[u8]) -> Result<(), Error> {
        Self::fields(bytes).map(|_| ())
    }

    /// Decode a complete verifier or stop request.
    pub fn decode(bytes: &[u8]) -> Result<Self, Error> {
        let (target, transcript) = Self::fields(bytes)?;
        Ok(Self {
            target: target.into(),
            transcript: transcript.into(),
        })
    }
}

/// Result of one verifier pass.
pub type Verdict = VerdictData<String, Vec<String>>;

/// Borrow the previous verifier result while encoding a planner request.
pub type VerdictRef<'a> = VerdictData<&'a str, &'a [String]>;

/// The same verifier fields are read and written in all three contexts:
/// owned replies, borrowed planner inputs and in-place reply validation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VerdictData<Text, Gaps> {
    /// Score from zero to one hundred inclusive.
    pub score: u8,
    /// Whether the target is satisfied.
    pub satisfied: bool,
    /// One of `missing`, `claim_only`, `supported`, `verified`.
    pub evidence_quality: Text,
    /// Remaining issues for the planner.
    pub critical_gaps: Gaps,
    /// One-line description of the work performed.
    pub iteration_summary: Text,
    /// Explanation of the decision.
    pub reason: Text,
}

impl<'a> From<&'a Verdict> for VerdictRef<'a> {
    fn from(value: &'a Verdict) -> Self {
        Self {
            score: value.score,
            satisfied: value.satisfied,
            evidence_quality: &value.evidence_quality,
            critical_gaps: &value.critical_gaps,
            iteration_summary: &value.iteration_summary,
            reason: &value.reason,
        }
    }
}

const EVIDENCE: [&str; 4] = ["missing", "claim_only", "supported", "verified"];

fn score(value: u8) -> Result<u8, Error> {
    if value > 100 {
        return Err(Error::Invalid);
    }
    Ok(value)
}

// The direct driver validates the same fields without retaining a verdict
// or allocating a copy of the list of gaps.
type VerdictFields<'a> = VerdictData<&'a str, ()>;

impl<'a> VerdictFields<'a> {
    fn read(r: &mut Reader<'a>, gap: impl FnMut(&'a str)) -> Result<Self, Error> {
        let score = score(r.byte()?)?;
        let satisfied = r.boolean()?;
        let evidence_quality = EVIDENCE.get(usize::from(r.byte()?)).ok_or(Error::Invalid)?;
        r.texts(gap)?;
        Ok(Self {
            score,
            satisfied,
            evidence_quality,
            critical_gaps: (),
            iteration_summary: r.text()?,
            reason: r.text()?,
        })
    }
}

impl VerdictRef<'_> {
    fn write(&self, w: &mut Writer) -> Result<(), Error> {
        let evidence = EVIDENCE
            .iter()
            .position(|&name| name == self.evidence_quality)
            .ok_or(Error::Invalid)?;
        w.byte(score(self.score)?)?;
        w.byte(self.satisfied.into())?;
        w.byte(evidence as u8)?;
        w.texts(self.critical_gaps)?;
        w.text(self.iteration_summary)?;
        w.text(self.reason)
    }
}

impl Verdict {
    /// Encode the verifier's response.
    pub fn encode(&self) -> Result<Vec<u8>, Error> {
        let mut w = Writer::new(9)?;
        VerdictRef::from(self).write(&mut w)?;
        Ok(w.finish())
    }

    fn read(r: &mut Reader<'_>) -> Result<Self, Error> {
        let mut critical_gaps = Vec::new();
        let fields = VerdictFields::read(r, |g| critical_gaps.push(g.to_owned()))?;
        Ok(Self {
            score: fields.score,
            satisfied: fields.satisfied,
            evidence_quality: fields.evidence_quality.into(),
            critical_gaps,
            iteration_summary: fields.iteration_summary.into(),
            reason: fields.reason.into(),
        })
    }

    /// Validate an entire reply in place without allocating.
    pub fn validate(bytes: &[u8]) -> Result<(), Error> {
        Reader::decode(bytes, |r| VerdictFields::read(r, |_| {}).map(|_| ()))
    }

    /// Decode a complete verifier response.
    pub fn decode(bytes: &[u8]) -> Result<Self, Error> {
        Reader::decode(bytes, Self::read)
    }
}

/// Planner request after one or more worker iterations.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Plan {
    /// Objective set by the caller.
    pub target: String,
    /// Verifier iteration summaries in iteration order, the latest last.
    pub history: Vec<String>,
    /// Most recent verification.
    pub last: Verdict,
    /// Continuity notes from the previous plan.
    pub planner_notes: String,
}

impl Plan {
    /// Encode a planner request without copying the summary history first.
    pub fn encode_parts<'a>(
        target: &str,
        history: &[String],
        last: impl Into<VerdictRef<'a>>,
        planner_notes: &str,
    ) -> Result<Vec<u8>, Error> {
        let mut w = Writer::new(15)?;
        w.text(target)?;
        w.texts(history)?;
        last.into().write(&mut w)?;
        w.text(planner_notes)?;
        Ok(w.finish())
    }

    /// Encode the planner request.
    pub fn encode(&self) -> Result<Vec<u8>, Error> {
        Self::encode_parts(&self.target, &self.history, &self.last, &self.planner_notes)
    }

    /// Decode the planner request, including the nested verdict.
    pub fn decode(bytes: &[u8]) -> Result<Self, Error> {
        Reader::decode(bytes, |r| {
            let target = r.text()?.to_owned();
            let mut history = Vec::new();
            r.texts(|s| history.push(s.to_owned()))?;
            Ok(Self {
                target,
                history,
                last: Verdict::read(r)?,
                planner_notes: r.text()?.to_owned(),
            })
        })
    }
}

/// One proposed next step from the planner.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Directive {
    /// Next worker instruction.
    pub directive: String,
    /// Context for the next iteration.
    pub continuity_brief: String,
    /// Updated planner notes.
    pub planner_notes: String,
    /// Whether the planner changed strategy.
    pub strategy_change: bool,
    /// Explanation of any strategy change.
    pub change_note: String,
}

impl Directive {
    /// Encode a planner response.
    pub fn encode(&self) -> Result<Vec<u8>, Error> {
        let mut w = Writer::new(9)?;
        w.text(&self.directive)?;
        w.text(&self.continuity_brief)?;
        w.text(&self.planner_notes)?;
        w.byte(self.strategy_change.into())?;
        w.text(&self.change_note)?;
        Ok(w.finish())
    }

    /// Decode a complete planner response.
    pub fn decode(bytes: &[u8]) -> Result<Self, Error> {
        Reader::decode(bytes, |r| {
            Ok(Self {
                directive: r.text()?.to_owned(),
                continuity_brief: r.text()?.to_owned(),
                planner_notes: r.text()?.to_owned(),
                strategy_change: r.boolean()?,
                change_note: r.text()?.to_owned(),
            })
        })
    }
}

/// Explicit stop or continue decision.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Stop {
    /// Whether to stop the loop.
    pub stop: bool,
    /// Explanation of the decision.
    pub reason: String,
}

impl Stop {
    /// Encode the stop response.
    pub fn encode(&self) -> Result<Vec<u8>, Error> {
        let mut w = Writer::new(self.reason.len().saturating_add(3))?;
        w.byte(self.stop.into())?;
        w.text(&self.reason)?;
        Ok(w.finish())
    }

    /// Decode a complete stop response.
    pub fn decode(bytes: &[u8]) -> Result<Self, Error> {
        Reader::decode(bytes, |r| {
            Ok(Self {
                stop: r.boolean()?,
                reason: r.text()?.to_owned(),
            })
        })
    }
}
