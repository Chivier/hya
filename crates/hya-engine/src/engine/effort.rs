use crate::provider::ReasoningEffort as E;
use hya_domain::domain::ModelRef as M;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum EffortSource {
    Suffix,
    Agent,
    Preference,
    ModelDefault,
    GlobalDefault,
    None,
}
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AgentEffortSource {
    Preference,
    Configured,
    Authored,
}
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct EffectiveEffort {
    pub effort: Option<E>,
    pub source: EffortSource,
}
pub(crate) fn agent_effort(
    p: Option<E>,
    c: Option<E>,
    a: Option<E>,
) -> Option<(E, AgentEffortSource)> {
    use AgentEffortSource as A;
    [(p, A::Preference), (c, A::Configured), (a, A::Authored)]
        .into_iter()
        .find_map(|(e, s)| Some((e?, s)))
}
pub(crate) fn resolve_effort(
    m: &M,
    a: Option<E>,
    p: Option<E>,
    md: Option<E>,
    gd: Option<E>,
    vs: Option<&[String]>,
) -> EffectiveEffort {
    use EffortSource as S;
    let pick = match m.as_str().rsplit_once('#') {
        Some((_, sfx)) => E::parse(sfx).map(|e| (e, S::Suffix)),
        None => [
            (a, S::Agent),
            (p, S::Preference),
            (md, S::ModelDefault),
            (gd, S::GlobalDefault),
        ]
        .into_iter()
        .find_map(|(e, s)| Some((e?, s))),
    };
    let ok = |e: E| e == E::Off || vs.is_none_or(|vs| vs.iter().any(|v| E::parse(v) == Some(e)));
    if let Some((e, source)) = pick
        && let Some(resolved) = e.fallback_for(ok)
    {
        if resolved != e {
            tracing::warn!(
                model = %m,
                requested = e.as_str(),
                effective = resolved.as_str(),
                "unsupported reasoning effort for model; downgraded along fallback chain"
            );
        }
        return EffectiveEffort {
            effort: Some(resolved),
            source,
        };
    }
    if pick.is_some() || m.as_str().contains('#') {
        tracing::warn!(model = %m, "invalid reasoning effort for model; omitting effort");
    }
    EffectiveEffort {
        effort: None,
        source: S::None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn effort_precedence_and_invalid_values() {
        let vs: Vec<String> = ["low", "medium", "high"]
            .into_iter()
            .map(Into::into)
            .collect();
        let r = |m, a, p, md, gd| resolve_effort(&M::new(m), a, p, md, gd, Some(&vs));
        let mk = |effort, source| EffectiveEffort { effort, source };
        assert_eq!(
            r("m#high", Some(E::Low), None, None, None),
            mk(Some(E::High), EffortSource::Suffix)
        );
        assert_eq!(
            r("m", Some(E::High), Some(E::Medium), None, None),
            mk(Some(E::High), EffortSource::Agent)
        );
        assert_eq!(
            r("m", None, Some(E::Medium), Some(E::Low), None),
            mk(Some(E::Medium), EffortSource::Preference)
        );
        assert_eq!(
            r("m", None, None, Some(E::Low), Some(E::Medium)),
            mk(Some(E::Low), EffortSource::ModelDefault)
        );
        assert_eq!(
            r("m", None, None, None, Some(E::Medium)),
            mk(Some(E::Medium), EffortSource::GlobalDefault)
        );
        let none = mk(None, EffortSource::None);
        assert_eq!(r("m", None, None, None, None), none);
        assert_eq!(r("m#bad", Some(E::High), None, None, None), none);
        assert_eq!(
            r("m", Some(E::Max), None, None, None),
            mk(Some(E::High), EffortSource::Agent)
        );
        assert_eq!(
            r("m", Some(E::Minimal), None, None, None),
            mk(Some(E::Low), EffortSource::Agent)
        );
    }
}
