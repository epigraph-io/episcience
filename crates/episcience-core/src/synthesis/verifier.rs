//! Verifier types used by Stage 6 (Phase 4).
//!
//! A [`SynthesisSkill`] runs its [`verify`] method against a generated
//! narrative + cluster context and returns a [`VerificationOutcome`].
//! The pipeline routes Accept → `status = 'complete'`; Reject → either
//! refinement (Task 7.1) or `status = 'rejected'`.
//!
//! [`SynthesisSkill`]: crate::synthesis::skill::SynthesisSkill
//! [`verify`]: crate::synthesis::skill::SynthesisSkill::verify

use std::cell::OnceCell;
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
    /// The texts the narrative was written from; a commit or a lot number
    /// that one of them has is no shortened claim id.
    pub sources: &'a [&'a str],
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
    if let Some(reason) = citation_violation(ctx.narrative, ctx.cluster_member_ids, ctx.sources) {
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
/// 1. a full id outside `members`: its groups with a dash in all four gaps,
///    whatever stands next to it; or in three of them, with no further hex
///    digit at either end (a removed tag or mark ends a run of digits); or 32
///    hex digits in brackets;
/// 2. a shortened id: 8 or more hex digits standing alone, or 6 or more in
///    brackets, that begin a member's id; or a token in brackets or after the
///    word `claim` that is the start of some other id (its first 8 digits,
///    letters among them, or more).
///
/// Ids are compared as a reader sees them ([`as_shown`]): in any case, with
/// any dash, with emphasis, white space or `.`, `/`, `~`, `_`, `\u{b7}` between
/// their groups too.
///
/// A token that one of `sources` has, whole, as its start or as one of its
/// parts between dashes, is that source's own, and no violation. The start or a
/// part of a full id does not count, nor does a token that is cited: a full
/// dashed id anywhere in brackets, or the start of a member's in brackets with
/// no other words.
///
/// Left alone, being as likely something else: a bare hex token that begins no
/// member id (a commit, a checksum), groups joined by fewer dashes, a token
/// among other words in brackets, bracketed numbers, dates and formulas, and
/// anything inside a web address. `text` is to be a narrative that
/// [`strip_unsourced_links`] has cleaned, so every address in it is a source's.
///
/// [`strip_unsourced_links`]: crate::synthesis::links::strip_unsourced_links
pub fn citation_violation(
    text: &str,
    members: &[Uuid],
    sources: &[&str],
) -> Option<VerificationReason> {
    static RE: OnceLock<[Regex; 5]> = OnceLock::new();
    let [full, run, bracket, short, claim] = RE.get_or_init(|| {
        [
            r"([0-9a-f]{8})([\s_./~\u{b7}-]+)([0-9a-f]{4})([\s_./~\u{b7}-]+)([0-9a-f]{4})([\s_./~\u{b7}-]+)([0-9a-f]{4})([\s_./~\u{b7}-]+)([0-9a-f]{12})",
            r"[0-9a-z_]+(?:-[0-9a-z_]+)*",
            r"\[([^\[\]]+)\]",
            r"^[0-9a-f]{8}(?:-[0-9a-f]{4}){0,3}(?:-[0-9a-f]{0,12})?$",
            r"\bclaims?(?:\s+ids?)?[\s:#*`_]+([0-9a-f]{8}(?:-[0-9a-f]+)*)(?:[^0-9a-z]|$)",
        ]
        .map(|re| Regex::new(re).expect("static regex"))
    });

    let marked = with_tag_marks(&without_addresses(text));
    let text = marked.replace(TAG, "");
    let known: HashSet<Uuid> = members.iter().copied().collect();
    let hallucinated = |id: Uuid| {
        (!known.contains(&id)).then_some(VerificationReason::HallucinatedCitation { claim_id: id })
    };
    // Read only once a token needs it.
    let source_tokens = OnceCell::new();
    let sourced = |t: &str| {
        let (whole, starts) = source_tokens.get_or_init(|| {
            let (mut whole, mut starts) = (HashSet::new(), vec![]);
            for source in sources {
                let shown = as_shown(source);
                for token in run.find_iter(&shown) {
                    let token = token.as_str().trim_matches('_');
                    whole.insert(token.to_string());
                    // Part of a claim id is no name of its own.
                    if !full.is_match(token) && Uuid::parse_str(token).is_err() {
                        whole.extend(token.split('-').map(str::to_string));
                        starts.push(token.to_string());
                    }
                }
                // An id is the source's too when it touches other characters.
                whole.extend(full.find_iter(&shown).map(|m| m.as_str().to_string()));
            }
            starts.sort();
            (whole, starts)
        });
        let next = starts.get(starts.partition_point(|s| s.as_str() < t));
        whole.contains(t) || next.is_some_and(|s| s.starts_with(t))
    };
    // Without tags, emphasis and line breaks (`<br>`), none of which hides an
    // id, and the places where one stood.
    let (mut plain, mut removed) = (String::new(), HashSet::new());
    let mut rest = marked.as_str();
    while let Some(c) = rest.chars().next() {
        let mark = match c {
            '*' | '`' | '\u{b}' | TAG => 1,
            '~' if rest.starts_with("~~") => 2,
            _ => 0,
        };
        if mark > 0 {
            removed.insert(plain.len());
        } else {
            plain.push(c);
        }
        rest = &rest[mark.max(c.len_utf8())..];
    }
    let brackets: Vec<_> = bracket.find_iter(&plain).map(|m| m.range()).collect();
    if let Some(reason) = full.captures_iter(&plain).find_map(|c| {
        let whole = c.get(0).expect("group 0");
        let id = Uuid::parse_str(&[&c[1], &c[3], &c[5], &c[7], &c[9]].concat()).ok()?;
        let dashes = [2, 4, 6, 8].iter().filter(|g| c[**g].contains('-')).count();
        let hex = |c: char| c.is_ascii_hexdigit();
        let (start, end) = (whole.start(), whole.end());
        let longer = plain[..start].ends_with(hex) && !removed.contains(&start)
            || plain[end..].starts_with(hex) && !removed.contains(&end);
        if dashes < 3 || dashes == 3 && longer {
            return None;
        }
        let at = brackets.partition_point(|b| b.end <= whole.start());
        let cited = brackets.get(at).is_some_and(|b| b.start < whole.start());
        if !cited && sourced(&id.to_string()) {
            return None;
        }
        hallucinated(id)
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
        .find_map(|t| shortened(t).filter(|_| !sourced(t)))
    {
        return Some(reason);
    }

    // The start of an id that is no member's.
    let unknown = |t: &str| {
        let head = t.get(..8).unwrap_or_default();
        let mixed = head.bytes().any(|b| b.is_ascii_digit())
            && head.bytes().any(|b| b.is_ascii_alphabetic());
        (mixed && short.is_match(t) && !sourced(t)).then(|| {
            VerificationReason::AbbreviatedCitation {
                token: t.to_string(),
                claim_id: None,
            }
        })
    };
    let parts = bracket
        .captures_iter(&text)
        .flat_map(|group| group.get(1).expect("group 1").as_str().split([',', ';']));
    for part in parts {
        let tokens: Vec<&str> = part
            .split(|c: char| c.is_whitespace() || "&/:|\u{2026}".contains(c))
            .map(|t| t.trim_matches(|c: char| !c.is_ascii_alphanumeric()))
            .filter(|t| !NOT_PROSE.contains(t))
            .collect();
        // Other words around a token make it prose, not a citation.
        if !tokens.iter().all(|t| is_hex(t)) {
            continue;
        }
        for t in tokens {
            let reason = match Uuid::parse_str(t) {
                Ok(id) => hallucinated(id).filter(|_| t.contains('-') || !sourced(t)),
                Err(_) if t.len() < 6 => None,
                Err(_) => shortened(t).or_else(|| unknown(t)),
            };
            if reason.is_some() {
                return reason;
            }
        }
    }
    claim
        .captures_iter(&text)
        .find_map(|c| unknown(c.get(1).expect("group 1").as_str()))
}

/// Words that stand before a citation inside its brackets.
const NOT_PROSE: [&str; 11] = [
    "",
    "and",
    "claim",
    "claims",
    "id",
    "ids",
    "ref",
    "refs",
    "reference",
    "see",
    "cf",
];

/// Where [`with_tag_marks`] removed a tag.
const TAG: char = '\u{1}';

/// `text` with one spelling per id: character references and backslash escapes
/// resolved, `<sub>` and `<sup>` tags gone (a `<br>` as `\u{b}`), every dash a
/// hyphen, full-width characters as ASCII, no character that shows nothing,
/// lowercase.
fn as_shown(text: &str) -> String {
    with_tag_marks(text).replace(TAG, "")
}

/// [`as_shown`] with a [`TAG`] in the place of each `<sub>` and `<sup>` tag.
fn with_tag_marks(text: &str) -> String {
    static MARKUP: OnceLock<Regex> = OnceLock::new();
    let markup = MARKUP.get_or_init(|| {
        Regex::new(
            r"&(?:#[xX]([0-9a-fA-F]{1,6})|#([0-9]{1,7})|([a-zA-Z]{2,8}));|</?su[bp]>|(<br ?/?>)",
        )
        .expect("static regex")
    });
    markup
        .replace_all(text, |c: &regex::Captures<'_>| {
            let code = match (c.get(1), c.get(2)) {
                (Some(hex), _) => u32::from_str_radix(hex.as_str(), 16).ok(),
                (_, Some(decimal)) => decimal.as_str().parse().ok(),
                _ => {
                    return match c.get(3).map(|name| name.as_str()) {
                        Some("hyphen" | "dash" | "ndash" | "mdash" | "minus") => "-",
                        Some("nbsp") => " ",
                        Some("middot" | "sdot") => "\u{b7}",
                        Some("hellip") => "\u{2026}",
                        Some("amp") => "&",
                        Some("shy" | "zwj" | "zwnj") => "",
                        Some(_) => "\u{fffd}",
                        None if c.get(4).is_some() => "\u{b}",
                        None => return TAG.to_string(),
                    }
                    .to_string()
                }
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
            sources: &[],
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
            sources: &[],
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
            sources: &[],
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
        verdict_with(extra, &[])
    }

    /// [`verdict`] on a narrative written from `sources`.
    fn verdict_with(extra: &str, sources: &[&str]) -> Option<VerificationReason> {
        let narrative = format!("Seen [{MEMBER}]. {extra}");
        let ctx = VerificationContext {
            synthesis_id: Uuid::nil(),
            query: "q",
            narrative: &narrative,
            cluster_member_ids: &[MEMBER.parse().unwrap()],
            sources,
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
            format!("claim{OUTSIDE}."),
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
            OUTSIDE.replacen('-', " ", 1),
            OUTSIDE.replace('-', "&ndash;"),
            OUTSIDE.replace('-', "&mdash;"),
            OUTSIDE.replace('-', "&minus;"),
            OUTSIDE.replace('-', "-&nbsp;"),
            OUTSIDE.replace("9e", "9e<sub></sub>"),
            OUTSIDE.replace("9e", "9<sup>e</sup>"),
            OUTSIDE.replace("9e", "9e<br>"),
            OUTSIDE.replace("9e", "~~9e~~"),
            OUTSIDE.replace("-9", "<br />-9"),
            OUTSIDE.replacen('-', ".", 1),
            OUTSIDE.replacen('-', "/", 1),
            OUTSIDE.replacen('-', "~", 1),
            OUTSIDE.replacen('-', " \u{b7} ", 1),
            OUTSIDE.replacen('-', "&middot;", 1),
            OUTSIDE.replacen('-', "        ", 1),
            OUTSIDE.replace("7425", "**7425**"),
            format!("[{MEMBER}<sup>{OUTSIDE}</sup>]"),
            format!("[{MEMBER}{OUTSIDE}]"),
            format!("[{OUTSIDE}{OUTSIDE}]"),
            format!("<sup>{MEMBER}</sup><sup>{OUTSIDE}</sup>"),
            format!("evidence<sup>{OUTSIDE}</sup>"),
            format!("the**{OUTSIDE}**"),
            format!("{OUTSIDE}<sup>2</sup>"),
            format!("[{OUTSIDE}<sup>2</sup>]"),
            format!("source{OUTSIDE}"),
            format!("figure{OUTSIDE}"),
            format!("`{OUTSIDE}`"),
            format!("claim_{OUTSIDE}"),
            format!("1{OUTSIDE}"),
            format!("{OUTSIDE}0"),
            format!("the<sup>{}</sup>2", OUTSIDE.replacen('-', " ", 1)),
            format!("**e**{}~~2~~", OUTSIDE.replacen('-', " ", 1)),
            format!("e<br>{}`2`", OUTSIDE.replacen('-', ".", 1)),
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
            ("[7c9e6679&hellip;]", "7c9e6679", None),
            ("[7c9e6679<br>]", "7c9e6679", None),
            ("[ref 7c9e6679]", "7c9e6679", None),
            ("[7c9e6679, see x]", "7c9e6679", None),
            (
                "claim 7c9e6679-7425-40de agrees",
                "7c9e6679-7425-40de",
                None,
            ),
            ("Claim ID: `7c9e6679`.", "7c9e6679", None),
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
            "[cell 4e102f7a], claims 20240105, claim 1a2b3c4d5e and reclaim 7c9e6679".into(),
            "20240105 1200 1300 1400 123456789012".into(),
            "10000000 2000-3000 4000 500000000000".into(),
            "0.12345678 1234 5678 - 1234 123456789012".into(),
            "10000000-2000 3000-4000 500000000000".into(),
            format!("{MEMBER}<sup>2</sup>, the**{MEMBER}**, [{MEMBER}{MEMBER}]"),
            format!("1{0} and {0}0", OUTSIDE.replacen('-', " ", 1)),
            "sample 12ab34cd_0001_0002_0003_000000000001".into(),
            OUTSIDE.replace('-', "."),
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

    /// What a source has is no violation, except as a citation: a full id or
    /// the start of a member's in brackets.
    #[test]
    fn accepts_a_token_that_a_source_has() {
        const JOINED: &str = "3b241101-e2bb-4255-8caf-4136c566a962";
        let md5 = "d41d8cd98f00b204e9800998ecf8427e";
        let source = format!(
            "Lot 1A2B3C4D, _e3b0c442_ and 3d5e7f90-0001 of 20240105/1a2b3c4e, {md5}, \
             claim {OUTSIDE}, 0190a3c4, commit 5a6b7c8d9e0f, SN-2b3c4d5e, x-{OUTSIDE}, \
             file{JOINED}."
        );
        for extra in [
            "[1a2b3c4d]".into(),
            "[e3b0c442], claim e3b0c442".into(),
            "[3d5e7f90-0001]".into(),
            "[20240105/1a2b3c4e]".into(),
            format!("[{md5}]"),
            format!("As claim {OUTSIDE} shows"),
            format!("In file{JOINED}"),
            "commit 0190a3c4".into(),
            "[5a6b7c8d], [commit 5a6b7c8d9e], claim 5a6b7c8d".into(),
            "[2b3c4d5e]".into(),
        ] {
            assert_eq!(verdict_with(&extra, &["x", &source]), None, "{extra}");
            assert!(verdict_with(&extra, &["x"]).is_some(), "{extra}");
        }
        for extra in [
            format!("[{OUTSIDE}]"),
            format!("[see {OUTSIDE}, x]"),
            format!("[{}]", OUTSIDE.replace("7425", "**7425**")),
            format!("[{}]", OUTSIDE.replacen('-', ".", 1)),
            format!("[as {OUTSIDE} says]"),
            format!("[{MEMBER}; {}]", OUTSIDE.replace('-', "&ndash;")),
            "[0190a3c4]".into(),
            "[1a2b3c4]".into(),
            "[1a2b3c4d-0001]".into(),
            "[7c9e6679]".into(),
            "claim 7c9e6679-7425 agrees".into(),
            "[6b7c8d9e]".into(),
            "[d41d8cd9]".into(),
        ] {
            let found = verdict_with(&extra, &[&source]).is_some();
            assert_eq!(found, extra != "[1a2b3c4]", "{extra}");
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
            sources: &[],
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
            "7c9e6679 ".repeat(20_000),
            "claim ".repeat(30_000),
        ]
        .concat();
        let begun = std::time::Instant::now();
        assert_eq!(citation_violation(&text, &members, &[&text]), None);
        assert!(begun.elapsed().as_secs() < 3, "{:?}", begun.elapsed());
    }
}
