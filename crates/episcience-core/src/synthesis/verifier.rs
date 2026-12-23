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

use crate::synthesis::links::without_addresses;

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
/// when there is none. In order:
///
/// 1. a full id outside `members`: dashed, wherever it stands, or 32 hex
///    digits in brackets;
/// 2. a shortened id: 8 or more hex digits standing alone, or 6 or more in
///    brackets, that begin a member's id; or a bracketed token that is the
///    start of some other id (its first 8 digits, letters among them, or more).
///
/// Ids are compared as a reader sees them ([`as_shown`]): in any case, with
/// any dash, with emphasis or white space between their groups.
///
/// Left alone, being as likely something else: a bare hex token that begins no
/// member id (a commit, a checksum), bracketed numbers, dates and formulas, and
/// anything inside a web address. `text` is to be a narrative that
/// [`strip_unsourced_links`] has cleaned, so every address in it is a source's.
///
/// [`strip_unsourced_links`]: crate::synthesis::links::strip_unsourced_links
pub fn citation_violation(text: &str, members: &[Uuid]) -> Option<VerificationReason> {
    static RE: OnceLock<[Regex; 4]> = OnceLock::new();
    let [full, run, bracket, short] = RE.get_or_init(|| {
        [
            r"([0-9a-f]{8})[\s_-]{1,4}([0-9a-f]{4})[\s_-]{1,4}([0-9a-f]{4})[\s_-]{1,4}([0-9a-f]{4})[\s_-]{1,4}([0-9a-f]{12})",
            r"[0-9a-z_]+(?:-[0-9a-z_]+)*",
            r"\[([^\[\]]+)\]",
            r"^[0-9a-f]{8}(?:-[0-9a-f]{4}){0,3}(?:-[0-9a-f]{0,12})?$",
        ]
        .map(|re| Regex::new(re).expect("static regex"))
    });

    let text = as_shown(&without_addresses(text));
    let known: HashSet<Uuid> = members.iter().copied().collect();
    let hallucinated = |id: Uuid| {
        (!known.contains(&id)).then_some(VerificationReason::HallucinatedCitation { claim_id: id })
    };
    let plain = text.replace(['*', '`', '~'], "");
    if let Some(reason) = full.captures_iter(&plain).find_map(|c| {
        let id = [&c[1], &c[2], &c[3], &c[4], &c[5]].concat();
        hallucinated(Uuid::parse_str(&id).ok()?)
    }) {
        return Some(reason);
    }

    let is_hex = |t: &str| t.bytes().all(|b| b.is_ascii_hexdigit() || b == b'-');
    // Sorted, so the ids a token begins stand where it would.
    let mut ids: Vec<(String, Uuid)> = known.iter().map(|m| (m.to_string(), *m)).collect();
    ids.sort();
    let shortened = |t: &str| {
        let (id, member) = ids.get(ids.partition_point(|(id, _)| id.as_str() < t))?;
        (id.len() > t.len() && id.starts_with(t)).then(|| VerificationReason::AbbreviatedCitation {
            token: t.to_string(),
            claim_id: Some(*member),
        })
    };
    if let Some(reason) = run
        .find_iter(&text)
        .map(|m| m.as_str())
        .filter(|t| t.len() >= 8 && is_hex(t))
        .find_map(shortened)
    {
        return Some(reason);
    }

    for group in bracket.captures_iter(&text) {
        let tokens: Vec<&str> = group[1]
            .split(|c: char| c.is_whitespace() || ",;&/:|\u{2026}".contains(c))
            .map(|t| t.trim_matches(|c: char| !c.is_ascii_alphanumeric()))
            .filter(|t| !["", "and", "claim", "claims", "id", "ids"].contains(t))
            .collect();
        // Words around a token make the bracket prose, not a citation.
        if !tokens.iter().all(|t| is_hex(t)) {
            continue;
        }
        for t in tokens {
            if let Ok(id) = Uuid::parse_str(t) {
                if let Some(reason) = hallucinated(id) {
                    return Some(reason);
                }
                continue;
            }
            if t.len() < 6 {
                continue;
            }
            if let Some(reason) = shortened(t) {
                return Some(reason);
            }
            let mixed = |t: &str| {
                t.bytes().any(|b| b.is_ascii_digit()) && t.bytes().any(|b| b.is_ascii_alphabetic())
            };
            if short.is_match(t) && mixed(&t[..8]) {
                return Some(VerificationReason::AbbreviatedCitation {
                    token: t.to_string(),
                    claim_id: None,
                });
            }
        }
    }
    None
}

/// `text` with one spelling per id: character references and backslash escapes
/// resolved, every dash a hyphen, full-width characters as ASCII, no character
/// that shows nothing, lowercase.
fn as_shown(text: &str) -> String {
    static REFERENCE: OnceLock<Regex> = OnceLock::new();
    let reference = REFERENCE.get_or_init(|| {
        Regex::new(r"&(?:#[xX]([0-9a-fA-F]{1,6})|#([0-9]{1,7})|(hyphen|dash|shy|zwn?j));")
            .expect("static regex")
    });
    reference
        .replace_all(text, |c: &regex::Captures<'_>| {
            let code = match (c.get(1), c.get(2)) {
                (Some(hex), _) => u32::from_str_radix(hex.as_str(), 16).ok(),
                (_, Some(decimal)) => decimal.as_str().parse().ok(),
                _ if c[3].ends_with('j') || &c[3] == "shy" => Some(0xad),
                _ => Some(0x2d),
            };
            code.and_then(char::from_u32)
                .unwrap_or('\u{fffd}')
                .to_string()
        })
        .chars()
        .filter_map(|c| match c {
            '\\' => None,
            '\u{2010}'..='\u{2015}' | '\u{2043}' | '\u{2212}' | '\u{fe58}' | '\u{fe63}' => {
                Some('-')
            }
            '\u{ad}' | '\u{34f}' | '\u{61c}' | '\u{180b}'..='\u{180f}' => None,
            '\u{200b}'..='\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2060}'..='\u{206f}' => None,
            '\u{fe00}'..='\u{fe0f}' | '\u{feff}' | '\u{e0000}'..='\u{e0fff}' => None,
            '\u{ff01}'..='\u{ff5e}' => char::from_u32(c as u32 - 0xfee0),
            c => Some(c),
        })
        .map(|c| c.to_ascii_lowercase())
        .collect()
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
            format!("[{}]", OUTSIDE.replace('-', "")),
            format!("claim_{OUTSIDE}_x"),
            format!("[7c9e6679]({OUTSIDE})"),
            OUTSIDE.replace('-', "\\-"),
            OUTSIDE.replace('-', "&#45;"),
            OUTSIDE.replace('-', "&hyphen;"),
            OUTSIDE.replace('7', "&#x37;"),
            OUTSIDE.replace('7', "\u{ff17}"),
            OUTSIDE.replace('-', "\u{2011}"),
            OUTSIDE.replace('-', "\u{2014}"),
            OUTSIDE.replace('-', "\u{ff0d}"),
            OUTSIDE.replace('-', "\u{2043}"),
            OUTSIDE.replace('-', "-\u{fe0f}\u{200e}"),
            OUTSIDE.replace('-', "-\n"),
            OUTSIDE.replace('-', " "),
            OUTSIDE.replace("7425", "**7425**"),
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
            ("[`7c9e6679`]", "7c9e6679", None),
            ("[**7c9e6679**]", "7c9e6679", None),
            ("[claim:7c9e6679]", "7c9e6679", None),
            ("[id 7c9e6679]", "7c9e6679", None),
            ("[#7c9e6679]", "7c9e6679", None),
            ("[7c9e6679...]", "7c9e6679", None),
            ("[7c9e6679\u{2026}]", "7c9e6679", None),
            (
                "[claim ids 7c9e6679-7425-40de-944b]",
                "7c9e6679-7425-40de-944b",
                None,
            ),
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
            "md5 d41d8cd98f00b204e9800998ecf8427e".into(),
            format!("dataset https://zenodo.example/r/{OUTSIDE}, and"),
            format!(
                "(www.zenodo.example/r/{}?v=0190a3c4)",
                OUTSIDE.to_uppercase()
            ),
            "cages [C60-C70-C84], [3a-3b-3c], [1e10-1e12], [13C6-15N2]".into(),
            "[100000-200000] [2.5e-10] [10e5, 10e6] [c2c12-c3h10]".into(),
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

    /// The check stays fast on a long text with many ids and members.
    #[test]
    fn a_long_narrative_is_checked_in_linear_time() {
        let members: Vec<Uuid> = (0..1000).map(|i| Uuid::from_u128(i << 64)).collect();
        let text = [
            "[7c9e66790 ".repeat(20_000),
            "7c9e6679-7425-".repeat(15_000),
            "[".repeat(200_000),
        ]
        .concat();
        let begun = std::time::Instant::now();
        assert_eq!(citation_violation(&text, &members), None);
        assert!(begun.elapsed().as_secs() < 3, "{:?}", begun.elapsed());
    }
}
