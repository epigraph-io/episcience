//! Verifier types used by Stage 6 (Phase 4).
//!
//! A [`SynthesisSkill`] runs its [`verify`] method against a generated
//! narrative + cluster context and returns a [`VerificationOutcome`].
//! The pipeline routes Accept → `status = 'complete'`; Reject → either
//! refinement (Task 7.1) or `status = 'rejected'`.
//!
//! [`SynthesisSkill`]: crate::synthesis::skill::SynthesisSkill
//! [`verify`]: crate::synthesis::skill::SynthesisSkill::verify

use std::collections::HashSet;
use std::sync::OnceLock;

use regex::Regex;
use uuid::Uuid;

/// The outcome of running a skill's verifier rubric. Persisted on the
/// row (Task 4.2 schema) so post-hoc inspection can see *why* a synthesis
/// was rejected.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, PartialEq)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum VerificationOutcome {
    Accept {
        /// The rubric name that produced this outcome (e.g. "default_citation").
        rubric: String,
        /// Free-form structured evidence (e.g. `{"cited_count": 7}`).
        evidence: serde_json::Value,
    },
    Reject {
        rubric: String,
        reason: VerificationReason,
        evidence: serde_json::Value,
    },
}

/// Why a verifier rejected the narrative. Each variant carries enough
/// identifying detail to point at the offending claim or cluster.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum VerificationReason {
    /// A claim in the cluster was not cited anywhere in the narrative.
    UncitedMember { claim_id: Uuid },
    /// A citation referred to a claim outside the cluster.
    HallucinatedCitation { claim_id: Uuid },
    /// A shortened claim id. `claim_id` is the member it abbreviates, `None`
    /// when it abbreviates no member.
    AbbreviatedCitation {
        token: String,
        claim_id: Option<Uuid>,
    },
    /// The narrative contradicts a kernel claim it should respect.
    /// (Reserved for future use — the default rubric does not check this.)
    KernelContradiction { claim_id: Uuid },
    /// Skill-specific veto with free-form detail.
    SkillRejection { detail: String },
}

/// Inputs to a verification pass.
#[derive(Debug)]
pub struct VerificationContext<'a> {
    pub synthesis_id: Uuid,
    pub query: &'a str,
    pub narrative: &'a str,
    pub cluster_member_ids: &'a [Uuid],
}

/// The default verifier rubric: no id in the narrative may name a claim
/// outside the cluster or be shortened (see [`citation_violation`]), and
/// every cluster member must appear as a citation `[<claim_id>]`.
///
/// This is the rubric `BaselineSkill::verify` delegates to (via the
/// trait default). Skills with stricter checks override.
pub fn default_citation_rubric(ctx: &VerificationContext<'_>) -> VerificationOutcome {
    let cite_re = Regex::new(r"\[([0-9a-f-]{36})\]").expect("static regex");
    let cited: HashSet<Uuid> = cite_re
        .captures_iter(ctx.narrative)
        .filter_map(|c| c[1].parse().ok())
        .collect();

    // 1. No id outside the cluster, and none shortened.
    if let Some(reason) = citation_violation(ctx.narrative, ctx.cluster_member_ids) {
        return VerificationOutcome::Reject {
            rubric: "default_citation".into(),
            reason,
            evidence: serde_json::json!({
                "members": ctx.cluster_member_ids.iter().map(|u| u.to_string()).collect::<Vec<_>>(),
            }),
        };
    }

    // 2. Every member must be cited at least once, in the canonical form.
    for m in ctx.cluster_member_ids {
        if !cited.contains(m) {
            return VerificationOutcome::Reject {
                rubric: "default_citation".into(),
                reason: VerificationReason::UncitedMember { claim_id: *m },
                evidence: serde_json::json!({
                    "cited": cited.iter().map(|u| u.to_string()).collect::<Vec<_>>(),
                }),
            };
        }
    }

    VerificationOutcome::Accept {
        rubric: "default_citation".into(),
        evidence: serde_json::json!({ "cited_count": cited.len() }),
    }
}

/// The first id in `text` that is not a full id of one of `members`, `None`
/// when there is none. Ids are found in any case and any position: bracketed,
/// several in one bracket, or bare. In order:
///
/// 1. a full id (dashed, or 32 hex digits standing alone) outside `members`;
/// 2. a shortened id: 8 or more hex digits standing alone, or 6 or more in
///    brackets, that begin a member's id; or a bracketed token of 8 or more
///    that begins none but mixes digits and letters.
///
/// A bare hex token that begins no member id is left alone: it is as likely a
/// commit or a checksum. So are bracketed years, dates and footnote numbers.
pub fn citation_violation(text: &str, members: &[Uuid]) -> Option<VerificationReason> {
    static FULL: OnceLock<Regex> = OnceLock::new();
    static RUN: OnceLock<Regex> = OnceLock::new();
    static BRACKET: OnceLock<Regex> = OnceLock::new();
    let full = FULL.get_or_init(|| {
        Regex::new(r"[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}")
            .expect("static regex")
    });
    let run = RUN.get_or_init(|| Regex::new(r"[0-9a-z_]+(?:-[0-9a-z_]+)*").expect("static regex"));
    let bracket = BRACKET.get_or_init(|| Regex::new(r"\[([^\[\]]+)\]").expect("static regex"));

    // One spelling per id: ASCII hyphens, no invisible characters, lowercase.
    let text: String = text
        .chars()
        .filter_map(|c| match c {
            '\u{2010}'..='\u{2013}' | '\u{2212}' => Some('-'),
            '\u{ad}' | '\u{200b}'..='\u{200d}' | '\u{2060}' | '\u{feff}' => None,
            c => Some(c.to_ascii_lowercase()),
        })
        .collect();
    let is_hex = |t: &str| t.bytes().all(|b| b.is_ascii_hexdigit() || b == b'-');
    let known: HashSet<Uuid> = members.iter().copied().collect();
    let member_strs: Vec<String> = members.iter().map(Uuid::to_string).collect();
    let shortened = |t: &str| {
        member_strs
            .iter()
            .position(|m| m.len() > t.len() && m.starts_with(t))
            .map(|i| VerificationReason::AbbreviatedCitation {
                token: t.to_string(),
                claim_id: Some(members[i]),
            })
    };

    let runs = || run.find_iter(&text).map(|m| m.as_str());
    let outside = full
        .find_iter(&text)
        .map(|m| m.as_str())
        .chain(runs().filter(|t| t.len() == 32 && !t.contains('-')))
        .filter_map(|t| Uuid::parse_str(t).ok())
        .find(|id| !known.contains(id));
    if let Some(claim_id) = outside {
        return Some(VerificationReason::HallucinatedCitation { claim_id });
    }

    if let Some(reason) = runs()
        .filter(|t| t.len() >= 8 && is_hex(t))
        .find_map(shortened)
    {
        return Some(reason);
    }
    for group in bracket.captures_iter(&text) {
        let tokens: Vec<&str> = group[1]
            .split(|c: char| c.is_whitespace() || matches!(c, ',' | ';' | '&'))
            .filter(|t| !matches!(*t, "" | "and" | "claim" | "claims"))
            .collect();
        // Words around a token make the bracket prose, not a citation.
        if !tokens.iter().all(|t| is_hex(t)) {
            continue;
        }
        for t in tokens {
            if t.len() < 6 || Uuid::parse_str(t).is_ok() {
                continue;
            }
            if let Some(reason) = shortened(t) {
                return Some(reason);
            }
            if t.len() >= 8
                && t.bytes().any(|b| b.is_ascii_digit())
                && t.bytes().any(|b| b.is_ascii_alphabetic())
            {
                return Some(VerificationReason::AbbreviatedCitation {
                    token: t.to_string(),
                    claim_id: None,
                });
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_when_every_member_is_cited_and_no_hallucinations() {
        let a = Uuid::new_v4();
        let b = Uuid::new_v4();
        let narrative = format!("Saw [{a}] and [{b}].");
        let ctx = VerificationContext {
            synthesis_id: Uuid::new_v4(),
            query: "q",
            narrative: &narrative,
            cluster_member_ids: &[a, b],
        };
        match default_citation_rubric(&ctx) {
            VerificationOutcome::Accept { rubric, evidence } => {
                assert_eq!(rubric, "default_citation");
                assert_eq!(evidence["cited_count"], 2);
            }
            other => panic!("expected Accept, got {other:?}"),
        }
    }

    #[test]
    fn rejects_when_member_is_uncited() {
        let a = Uuid::new_v4();
        let b = Uuid::new_v4();
        let narrative = format!("Only saw [{a}].");
        let ctx = VerificationContext {
            synthesis_id: Uuid::new_v4(),
            query: "q",
            narrative: &narrative,
            cluster_member_ids: &[a, b],
        };
        match default_citation_rubric(&ctx) {
            VerificationOutcome::Reject {
                rubric,
                reason: VerificationReason::UncitedMember { claim_id },
                ..
            } => {
                assert_eq!(rubric, "default_citation");
                assert_eq!(claim_id, b);
            }
            other => panic!("expected UncitedMember reject, got {other:?}"),
        }
    }

    #[test]
    fn rejects_when_citation_is_hallucinated() {
        let a = Uuid::new_v4();
        let intruder = Uuid::new_v4();
        let narrative = format!("Saw [{a}] and [{intruder}].");
        let ctx = VerificationContext {
            synthesis_id: Uuid::new_v4(),
            query: "q",
            narrative: &narrative,
            cluster_member_ids: &[a],
        };
        match default_citation_rubric(&ctx) {
            VerificationOutcome::Reject {
                rubric,
                reason: VerificationReason::HallucinatedCitation { claim_id },
                ..
            } => {
                assert_eq!(rubric, "default_citation");
                assert_eq!(claim_id, intruder);
            }
            other => panic!("expected HallucinatedCitation reject, got {other:?}"),
        }
    }

    const MEMBER: &str = "0190a3c4-1111-7000-8000-0000000000ab";
    const OUTSIDE: &str = "7c9e6679-7425-40de-944b-e07fc1f90ae7";

    /// The rubric's verdict on a narrative that cites `MEMBER` canonically
    /// and then carries `extra`: `None` for Accept.
    fn verdict(extra: &str) -> Option<VerificationReason> {
        let narrative = format!("Seen [{MEMBER}]. {extra}");
        let ctx = VerificationContext {
            synthesis_id: Uuid::nil(),
            query: "q",
            narrative: &narrative,
            cluster_member_ids: &[MEMBER.parse().unwrap()],
        };
        match default_citation_rubric(&ctx) {
            VerificationOutcome::Accept { .. } => None,
            VerificationOutcome::Reject { reason, .. } => Some(reason),
        }
    }

    /// An id outside the cluster is found in any case and any position.
    #[test]
    fn rejects_an_outside_id_in_every_form() {
        let upper = OUTSIDE.to_uppercase();
        for extra in [
            format!("[{OUTSIDE}]"),
            format!("[{upper}]"),
            format!("[{MEMBER}, {OUTSIDE}]"),
            format!("[{MEMBER}; {upper}]"),
            format!("As claim {OUTSIDE} shows."),
            format!("({upper})"),
            format!("[see {OUTSIDE}]"),
            OUTSIDE.replace('-', ""),
            OUTSIDE.replace('-', "\u{2011}"),
            format!("claim_{OUTSIDE}_x"),
        ] {
            assert_eq!(
                verdict(&extra),
                Some(VerificationReason::HallucinatedCitation {
                    claim_id: OUTSIDE.parse().unwrap()
                }),
                "{extra:?}"
            );
        }
    }

    #[test]
    fn rejects_a_shortened_id() {
        let member = Some(MEMBER.parse().unwrap());
        for (extra, token, claim_id) in [
            ("[0190a3c4]", "0190a3c4", member),
            ("[0190A3]", "0190a3", member),
            ("claim 0190a3c4-1111 agrees", "0190a3c4-1111", member),
            ("0190a3c4... agrees", "0190a3c4", member),
            ("[7c9e6679]", "7c9e6679", None),
            ("[0190b, 7C9E6679-7425]", "7c9e6679-7425", None),
        ] {
            assert_eq!(
                verdict(extra),
                Some(VerificationReason::AbbreviatedCitation {
                    token: token.into(),
                    claim_id
                }),
                "{extra:?}"
            );
        }
    }

    /// Text that only looks a little like an id is no violation, and neither
    /// is a further mention of a member in another form.
    #[test]
    fn accepts_member_mentions_and_ordinary_hex_or_numbers() {
        for extra in [
            MEMBER.to_uppercase(),
            format!("[{MEMBER}, {MEMBER}]"),
            MEMBER.replace('-', ""),
            "commit `7c9e667` and 7c9e6679".into(),
            "[2024] [1] [2024-01-05] [20240105] [decade]".into(),
            "sha256 9f86d081884c7d659a2feaa0c55ad015a3bf4f1b2b0b822cd15d6c15b0f00a08".into(),
            "[added 7c9e6679 later]".into(),
        ] {
            assert_eq!(verdict(&extra), None, "{extra:?}");
        }
    }

    /// Another form does not count as the citation each member needs.
    #[test]
    fn a_member_cited_only_in_a_group_is_uncited() {
        let (a, b): (Uuid, Uuid) = (MEMBER.parse().unwrap(), OUTSIDE.parse().unwrap());
        let ctx = VerificationContext {
            synthesis_id: Uuid::nil(),
            query: "q",
            narrative: &format!("Seen [{a}, {b}]."),
            cluster_member_ids: &[a, b],
        };
        assert!(matches!(
            default_citation_rubric(&ctx),
            VerificationOutcome::Reject {
                reason: VerificationReason::UncitedMember { .. },
                ..
            }
        ));
    }
}
