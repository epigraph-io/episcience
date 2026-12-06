//! Plan-vs-actual lab notebook pages.
//!
//! A page is assembled from a workflow lineage (the planned steps of one
//! workflow generation) plus the ACTUAL claims filed while running it and the
//! countersignatures over those claims. [`NotebookPage::assemble`] is pure:
//! the caller resolves the lineage from the graph and passes the time the
//! page is generated, so the same input always gives the same page.
//!
//! # Rules
//!
//! - **Status** of a planned step is read from its CURRENT actuals only (an
//!   actual no other actual on the page corrects): none is `pending`; any
//!   current actual that deviated is `deviation`; otherwise `done`. A
//!   deviated actual that a later, non-deviated actual corrects is `done`.
//! - **Corrections** come from `supersedes` on the actuals (the kernel's
//!   `claims.supersedes`; a plan step evolved through `step_lineage_id` is
//!   a new plan, not a correction, and is not read here). An actual is
//!   struck through when another actual on the page supersedes it AND was
//!   recorded strictly later (`recorded_at`, then claim id). The struck entry
//!   is dated by the correcting claim. In a chain A <- B <- C, A and B are
//!   struck and C is current. The "strictly later" rule means a cycle (or a
//!   claim that supersedes itself) can never strike every member: the latest
//!   member stays current. A `supersedes` that names a claim not on the page
//!   is ignored.
//! - **Plan claims sharing a step index** (sibling revisions of a step) are
//!   one step: one row, their texts one per line, their actuals counted
//!   once.
//! - **Unplanned** actuals (no step, or a step the plan does not have) are
//!   listed in their own section; nothing is dropped.
//! - **Sign-off** lists the countersignatures over claims on the page (plan
//!   or actual). One over any other claim is not this page's and is left
//!   out. A signature is called "verified" only when the caller passes a
//!   verification result (`verified`); the page never infers it.
//!
//! # Markdown format
//!
//! A title line, a Field|Value header table, a one-line summary, then the
//! sections `Plan vs actual` (Step|Plan|Actual|Status), `Deviations`,
//! `Unplanned actuals` and `Sign-off`. Times are `YYYY-MM-DD HH:MM UTC`;
//! claims are cited by their first eight characters in brackets. An actual
//! is `<time> <author>: <content> [<id8>]`; a struck one is wrapped in `~~`
//! and followed by `(corrected <time> by [<id8>])`. Several actuals in one
//! cell are joined by `<br>`; an empty cell is `-`.
//!
//! Every free-text field (names, goal, plan text, content, reasons, signers,
//! signature meanings) is escaped on its own before it is placed, so it
//! cannot break the table, open a strike-through, or become markup or a
//! link in a viewer that renders HTML inside Markdown: a backslash, `|`,
//! `~`, `[`, `]`, `*`, `_` and a backtick are backslash-escaped, `&`, `<`
//! and `>` become HTML entities and a line break becomes `<br>`. Only the page's own structure (cites, `~~`, `<br>`) is
//! written raw. The plain-text helpers ([`entry_text`], [`deviation_line`],
//! [`sign_off_line`], [`NotebookPage::title`]) are unescaped, for the PDF.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// The input: one workflow generation's plan plus what actually happened.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NotebookLineage {
    pub workflow_id: Uuid,
    pub canonical_name: String,
    pub generation: i32,
    pub goal: String,
    /// A label for this run of the workflow (e.g. its date and bench).
    #[serde(default)]
    pub run_label: Option<String>,
    #[serde(default)]
    pub started_at: Option<DateTime<Utc>>,
    /// Who ran it, as it should print (a display name or a role label).
    #[serde(default)]
    pub experimenter: Option<String>,
    pub plan: Vec<PlannedStep>,
    #[serde(default)]
    pub actuals: Vec<ActualClaim>,
    #[serde(default)]
    pub countersignatures: Vec<SignOff>,
}

/// One planned step (a step claim of the workflow).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PlannedStep {
    pub step_index: u32,
    pub claim_id: Uuid,
    pub text: String,
}

/// One actual claim filed during the run. `deviated` and `deviation_reason`
/// carry the names of the kernel's per-step execution beliefs.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ActualClaim {
    pub claim_id: Uuid,
    /// The planned step this actual reports on; `None` when it reports on no
    /// step.
    #[serde(default)]
    pub step_index: Option<u32>,
    pub content: String,
    pub recorded_at: DateTime<Utc>,
    pub author: String,
    #[serde(default)]
    pub deviated: bool,
    #[serde(default)]
    pub deviation_reason: Option<String>,
    /// The earlier actual this one corrects (`claims.supersedes`).
    #[serde(default)]
    pub supersedes: Option<Uuid>,
}

/// A countersignature over a claim on the page.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SignOff {
    pub claim_id: Uuid,
    pub signer: String,
    pub signature_meaning: String,
    pub signed_at: DateTime<Utc>,
    /// The result of verifying the signature, when the caller verified it;
    /// `None` prints neither "verified" nor "failed".
    #[serde(default)]
    pub verified: Option<bool>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StepStatus {
    Done,
    Deviation,
    Pending,
}

impl StepStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            StepStatus::Done => "done",
            StepStatus::Deviation => "deviation",
            StepStatus::Pending => "pending",
        }
    }
}

/// Which later actual corrected a struck entry, and when.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Correction {
    pub by: Uuid,
    pub at: DateTime<Utc>,
}

/// One actual as it prints; `corrected` is set when it is struck through.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct PageEntry {
    pub claim_id: Uuid,
    pub step_index: Option<u32>,
    pub content: String,
    pub recorded_at: DateTime<Utc>,
    pub author: String,
    pub deviated: bool,
    pub deviation_reason: Option<String>,
    pub corrected: Option<Correction>,
}

#[derive(Debug, Clone, Serialize)]
pub struct StepRow {
    pub step_index: u32,
    /// The plan claims with this index, by id (usually one; sibling
    /// revisions of a step share an index).
    pub plan_claim_ids: Vec<Uuid>,
    /// Their texts in the same order, one per line.
    pub plan_text: String,
    pub status: StepStatus,
    /// Every actual on this step, struck ones included, oldest first.
    pub entries: Vec<PageEntry>,
}

/// A deviation of a current actual; `step_index` is `None` for an
/// unplanned one.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct DeviationNote {
    pub step_index: Option<u32>,
    pub claim_id: Uuid,
    pub reason: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct PageHeader {
    pub workflow_id: Uuid,
    pub canonical_name: String,
    pub generation: i32,
    pub goal: String,
    pub run_label: Option<String>,
    pub started_at: Option<DateTime<Utc>>,
    pub experimenter: Option<String>,
    pub generated_at: DateTime<Utc>,
}

/// An assembled page, ready to render.
#[derive(Debug, Clone, Serialize)]
pub struct NotebookPage {
    pub header: PageHeader,
    pub steps: Vec<StepRow>,
    pub deviations: Vec<DeviationNote>,
    /// Actuals on no planned step, struck ones included, oldest first.
    pub unplanned: Vec<PageEntry>,
    pub sign_offs: Vec<SignOff>,
}

/// The ordering key of an actual: when it was recorded, then its id.
fn order_key(a: &ActualClaim) -> (DateTime<Utc>, Uuid) {
    (a.recorded_at, a.claim_id)
}

impl NotebookPage {
    /// Assemble the page for `lineage`, generated at `generated_at`.
    pub fn assemble(lineage: &NotebookLineage, generated_at: DateTime<Utc>) -> Self {
        let mut actuals: Vec<&ActualClaim> = lineage.actuals.iter().collect();
        actuals.sort_by_key(|a| order_key(a));
        let by_id: HashMap<Uuid, &ActualClaim> = actuals.iter().map(|a| (a.claim_id, *a)).collect();

        // The earliest strictly-later actual on the page that supersedes each
        // claim (see the module rules).
        let mut corrected_by: HashMap<Uuid, &ActualClaim> = HashMap::new();
        for a in &actuals {
            let Some(target) = a.supersedes else { continue };
            let Some(original) = by_id.get(&target) else {
                continue;
            };
            if order_key(a) <= order_key(original) {
                continue;
            }
            corrected_by
                .entry(target)
                .and_modify(|cur| {
                    if order_key(a) < order_key(cur) {
                        *cur = a;
                    }
                })
                .or_insert(a);
        }

        let entry = |a: &ActualClaim| PageEntry {
            claim_id: a.claim_id,
            step_index: a.step_index,
            content: a.content.clone(),
            recorded_at: a.recorded_at,
            author: a.author.clone(),
            deviated: a.deviated,
            deviation_reason: a.deviation_reason.clone(),
            corrected: corrected_by.get(&a.claim_id).map(|c| Correction {
                by: c.claim_id,
                at: c.recorded_at,
            }),
        };

        // One row per step index: plan claims that share an index (sibling
        // revisions of a step) are one step, so their actuals count once and
        // no second row reads as pending.
        let mut plan: BTreeMap<u32, Vec<&PlannedStep>> = BTreeMap::new();
        for p in &lineage.plan {
            plan.entry(p.step_index).or_default().push(p);
        }
        for rows in plan.values_mut() {
            rows.sort_by_key(|p| p.claim_id);
        }

        let mut deviations = Vec::new();
        let mut steps = Vec::with_capacity(plan.len());
        for (&step_index, rows) in &plan {
            let entries: Vec<PageEntry> = actuals
                .iter()
                .filter(|a| a.step_index == Some(step_index))
                .map(|a| entry(a))
                .collect();
            let current: Vec<&PageEntry> =
                entries.iter().filter(|e| e.corrected.is_none()).collect();
            let status = if current.is_empty() {
                StepStatus::Pending
            } else if current.iter().any(|e| e.deviated) {
                StepStatus::Deviation
            } else {
                StepStatus::Done
            };
            for e in current.iter().filter(|e| e.deviated) {
                deviations.push(DeviationNote {
                    step_index: Some(step_index),
                    claim_id: e.claim_id,
                    reason: e.deviation_reason.clone(),
                });
            }
            steps.push(StepRow {
                step_index,
                plan_claim_ids: rows.iter().map(|p| p.claim_id).collect(),
                plan_text: rows
                    .iter()
                    .map(|p| p.text.as_str())
                    .collect::<Vec<_>>()
                    .join("\n"),
                status,
                entries,
            });
        }

        let unplanned: Vec<PageEntry> = actuals
            .iter()
            .filter(|a| !matches!(a.step_index, Some(i) if plan.contains_key(&i)))
            .map(|a| entry(a))
            .collect();
        for e in unplanned
            .iter()
            .filter(|e| e.corrected.is_none() && e.deviated)
        {
            deviations.push(DeviationNote {
                step_index: None,
                claim_id: e.claim_id,
                reason: e.deviation_reason.clone(),
            });
        }

        let on_page: BTreeSet<Uuid> = lineage
            .plan
            .iter()
            .map(|p| p.claim_id)
            .chain(actuals.iter().map(|a| a.claim_id))
            .collect();
        let mut sign_offs: Vec<SignOff> = lineage
            .countersignatures
            .iter()
            .filter(|s| on_page.contains(&s.claim_id))
            .cloned()
            .collect();
        sign_offs.sort_by(|a, b| {
            (a.signed_at, a.claim_id, &a.signer, &a.signature_meaning).cmp(&(
                b.signed_at,
                b.claim_id,
                &b.signer,
                &b.signature_meaning,
            ))
        });

        NotebookPage {
            header: PageHeader {
                workflow_id: lineage.workflow_id,
                canonical_name: lineage.canonical_name.clone(),
                generation: lineage.generation,
                goal: lineage.goal.clone(),
                run_label: lineage.run_label.clone(),
                started_at: lineage.started_at,
                experimenter: lineage.experimenter.clone(),
                generated_at,
            },
            steps,
            deviations,
            unplanned,
            sign_offs,
        }
    }

    /// The page title.
    pub fn title(&self) -> String {
        self.title_with(str::to_string)
    }

    fn title_with(&self, text: impl Fn(&str) -> String) -> String {
        format!(
            "Lab notebook: {} (generation {})",
            text(&self.header.canonical_name),
            self.header.generation
        )
    }

    /// The header fields in print order (field, value).
    pub fn header_fields(&self) -> Vec<(&'static str, String)> {
        let h = &self.header;
        let mut fields = vec![
            ("Workflow", h.workflow_id.to_string()),
            ("Goal", h.goal.clone()),
        ];
        if let Some(run) = &h.run_label {
            fields.push(("Run", run.clone()));
        }
        if let Some(t) = h.started_at {
            fields.push(("Started", fmt_time(t)));
        }
        if let Some(who) = &h.experimenter {
            fields.push(("Experimenter", who.clone()));
        }
        fields.push(("Generated", fmt_time(h.generated_at)));
        fields
    }

    /// The one-line summary under the header.
    pub fn summary(&self) -> String {
        let count = |s: StepStatus| self.steps.iter().filter(|r| r.status == s).count();
        let corrections = self
            .steps
            .iter()
            .flat_map(|s| s.entries.iter())
            .chain(self.unplanned.iter())
            .filter(|e| e.corrected.is_some())
            .count();
        format!(
            "Steps: {} planned; {} done, {} deviation, {} pending. Corrections: {}.",
            self.steps.len(),
            count(StepStatus::Done),
            count(StepStatus::Deviation),
            count(StepStatus::Pending),
            corrections
        )
    }

    /// The page as Markdown (format in the module docs).
    pub fn to_markdown(&self) -> String {
        let mut out = String::new();
        out.push_str(&format!("# {}\n\n", self.title_with(escape)));
        out.push_str("| Field | Value |\n|---|---|\n");
        for (field, value) in self.header_fields() {
            out.push_str(&format!("| {field} | {} |\n", escape(&value)));
        }
        out.push_str(&format!("\n{}\n\n", self.summary()));

        out.push_str("## Plan vs actual\n\n");
        out.push_str("| Step | Plan | Actual | Status |\n|---|---|---|---|\n");
        for row in &self.steps {
            let actual = if row.entries.is_empty() {
                "-".to_string()
            } else {
                row.entries
                    .iter()
                    .map(entry_markdown)
                    .collect::<Vec<_>>()
                    .join("<br>")
            };
            out.push_str(&format!(
                "| {} | {} | {} | {} |\n",
                row.step_index,
                escape(&row.plan_text),
                actual,
                row.status.as_str()
            ));
        }

        out.push_str("\n## Deviations\n\n");
        if self.deviations.is_empty() {
            out.push_str("None recorded.\n");
        }
        for d in &self.deviations {
            out.push_str(&format!("- {}\n", deviation_line_with(d, escape)));
        }

        out.push_str("\n## Unplanned actuals\n\n");
        if self.unplanned.is_empty() {
            out.push_str("None.\n");
        }
        for e in &self.unplanned {
            out.push_str(&format!("- {}\n", entry_markdown(e)));
        }

        out.push_str("\n## Sign-off\n\n");
        if self.sign_offs.is_empty() {
            out.push_str("Not countersigned.\n");
        }
        for s in &self.sign_offs {
            out.push_str(&format!("- {}\n", sign_off_line_with(s, escape)));
        }
        out
    }
}

/// `YYYY-MM-DD HH:MM UTC`.
pub fn fmt_time(t: DateTime<Utc>) -> String {
    t.format("%Y-%m-%d %H:%M UTC").to_string()
}

/// The first eight characters of a claim id, as the page cites it.
pub fn short_id(id: Uuid) -> String {
    id.to_string()[..8].to_string()
}

/// An actual's text without its strike-through: `<time> <author>: <content>
/// [<id8>]`.
pub fn entry_text(e: &PageEntry) -> String {
    entry_text_with(e, str::to_string)
}

fn entry_text_with(e: &PageEntry, text: impl Fn(&str) -> String) -> String {
    format!(
        "{} {}: {} [{}]",
        fmt_time(e.recorded_at),
        text(&e.author),
        text(&e.content),
        short_id(e.claim_id)
    )
}

/// The note after a struck entry: `(corrected <time> by [<id8>])`.
pub fn correction_note(c: &Correction) -> String {
    format!("(corrected {} by [{}])", fmt_time(c.at), short_id(c.by))
}

/// A deviation line: `Step <n> [<id8>]: <reason>` (`Unplanned` for no step).
pub fn deviation_line(d: &DeviationNote) -> String {
    deviation_line_with(d, str::to_string)
}

fn deviation_line_with(d: &DeviationNote, text: impl Fn(&str) -> String) -> String {
    let at = match d.step_index {
        Some(i) => format!("Step {i}"),
        None => "Unplanned".to_string(),
    };
    let reason = match &d.reason {
        Some(r) => text(r),
        None => "(no reason recorded)".to_string(),
    };
    format!("{at} [{}]: {reason}", short_id(d.claim_id))
}

/// A sign-off line.
pub fn sign_off_line(s: &SignOff) -> String {
    sign_off_line_with(s, str::to_string)
}

fn sign_off_line_with(s: &SignOff, text: impl Fn(&str) -> String) -> String {
    let verified = match s.verified {
        Some(true) => "; signature verified",
        Some(false) => "; signature FAILED verification",
        None => "",
    };
    format!(
        "Countersigned ({}) by {} at {} on [{}]{verified}.",
        text(&s.signature_meaning),
        text(&s.signer),
        fmt_time(s.signed_at),
        short_id(s.claim_id)
    )
}

fn entry_markdown(e: &PageEntry) -> String {
    let text = entry_text_with(e, escape);
    match &e.corrected {
        Some(c) => format!("~~{text}~~ {}", correction_note(c)),
        None => text,
    }
}

/// Escape one free-text field for a Markdown table cell or list item: a
/// backslash, a `|` (column break), a `~` (strike-through), Markdown inline
/// syntax (link brackets, emphasis, code), HTML (`& < >`) or a line break in
/// the text must not change the page's structure or become markup.
fn escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '\\' | '|' | '~' | '[' | ']' | '*' | '_' | '`' => {
                out.push('\\');
                out.push(ch);
            }
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '\r' => {}
            '\n' => out.push_str("<br>"),
            _ => out.push(ch),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    fn t(min: u32) -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 1, 2, 9, min, 0).unwrap()
    }

    fn id(n: u128) -> Uuid {
        Uuid::from_u128(n)
    }

    fn step(i: u32) -> PlannedStep {
        PlannedStep {
            step_index: i,
            claim_id: id(1000 + u128::from(i)),
            text: format!("plan {i}"),
        }
    }

    fn actual(n: u128, step: Option<u32>, min: u32) -> ActualClaim {
        ActualClaim {
            claim_id: id(n),
            step_index: step,
            content: format!("actual {n}"),
            recorded_at: t(min),
            author: "Experimenter A".into(),
            deviated: false,
            deviation_reason: None,
            supersedes: None,
        }
    }

    fn lineage(plan: Vec<PlannedStep>, actuals: Vec<ActualClaim>) -> NotebookLineage {
        NotebookLineage {
            workflow_id: id(1),
            canonical_name: "example".into(),
            generation: 0,
            goal: "goal".into(),
            run_label: None,
            started_at: None,
            experimenter: None,
            plan,
            actuals,
            countersignatures: vec![],
        }
    }

    fn assemble(l: &NotebookLineage) -> NotebookPage {
        NotebookPage::assemble(l, t(59))
    }

    fn struck(page: &NotebookPage) -> Vec<(Uuid, Uuid)> {
        page.steps
            .iter()
            .flat_map(|s| s.entries.iter())
            .chain(page.unplanned.iter())
            .filter_map(|e| e.corrected.as_ref().map(|c| (e.claim_id, c.by)))
            .collect()
    }

    #[test]
    fn a_chain_strikes_all_but_its_head_each_dated_by_its_corrector() {
        let a = actual(1, Some(1), 1);
        let mut b = actual(2, Some(1), 2);
        b.supersedes = Some(id(1));
        let mut c = actual(3, Some(1), 3);
        c.supersedes = Some(id(2));
        let page = assemble(&lineage(vec![step(1)], vec![c, a, b]));
        assert_eq!(struck(&page), vec![(id(1), id(2)), (id(2), id(3))]);
        let entries = &page.steps[0].entries;
        assert_eq!(entries[0].corrected.as_ref().unwrap().at, t(2));
        assert_eq!(entries[1].corrected.as_ref().unwrap().at, t(3));
        assert!(entries[2].corrected.is_none());
        assert_eq!(page.steps[0].status, StepStatus::Done);
    }

    #[test]
    fn status_reads_the_current_actual_not_the_corrected_one() {
        // A deviated actual corrected by a plain one is done ...
        let mut a = actual(1, Some(1), 1);
        a.deviated = true;
        a.deviation_reason = Some("wrong buffer".into());
        let mut b = actual(2, Some(1), 2);
        b.supersedes = Some(id(1));
        // ... and a plain actual corrected by a deviated one is a deviation.
        let c = actual(3, Some(2), 3);
        let mut d = actual(4, Some(2), 4);
        d.supersedes = Some(id(3));
        d.deviated = true;
        let page = assemble(&lineage(vec![step(1), step(2)], vec![a, b, c, d]));
        assert_eq!(page.steps[0].status, StepStatus::Done);
        assert_eq!(page.steps[1].status, StepStatus::Deviation);
        // Only the current deviation is listed, without a reason it has none.
        assert_eq!(
            page.deviations,
            vec![DeviationNote {
                step_index: Some(2),
                claim_id: id(4),
                reason: None
            }]
        );
        assert!(page.to_markdown().contains("(no reason recorded)"));
    }

    #[test]
    fn plan_rows_sharing_an_index_are_one_step_not_a_false_pending() {
        // Two plan claims with one index (e.g. sibling revisions of a step)
        // and one actual on that step.
        let mut sibling = step(1);
        sibling.claim_id = id(2001);
        sibling.text = "plan 1, revised".into();
        let page = assemble(&lineage(
            vec![sibling, step(1)],
            vec![actual(1, Some(1), 1)],
        ));
        assert_eq!(page.steps.len(), 1, "one row per step index");
        let row = &page.steps[0];
        assert_eq!(row.status, StepStatus::Done);
        assert_eq!(row.plan_claim_ids, vec![id(1001), id(2001)]);
        assert_eq!(row.plan_text, "plan 1\nplan 1, revised");
        assert!(
            page.summary()
                .starts_with("Steps: 1 planned; 1 done, 0 deviation, 0 pending."),
            "{}",
            page.summary()
        );
        // Both plan texts print, in one cell.
        assert!(page
            .to_markdown()
            .contains("| 1 | plan 1<br>plan 1, revised | "));
    }

    #[test]
    fn one_deviated_current_actual_among_several_makes_the_step_a_deviation() {
        // Two current actuals on step 1, only the later one deviated.
        let a = actual(1, Some(1), 1);
        let mut b = actual(2, Some(1), 2);
        b.deviated = true;
        b.deviation_reason = Some("second aliquot spilled".into());
        let page = assemble(&lineage(vec![step(1)], vec![a, b]));
        assert!(struck(&page).is_empty());
        assert_eq!(page.steps[0].status, StepStatus::Deviation);
        assert_eq!(
            page.deviations,
            vec![DeviationNote {
                step_index: Some(1),
                claim_id: id(2),
                reason: Some("second aliquot spilled".into()),
            }]
        );
    }

    #[test]
    fn a_fork_is_dated_by_its_earliest_corrector() {
        // Two later actuals both supersede actual 1; the one recorded first
        // corrected it. Ids run against time so an id-order pick also fails.
        let a = actual(1, Some(1), 1);
        let mut early = actual(9, Some(1), 5);
        early.supersedes = Some(id(1));
        let mut late = actual(3, Some(1), 7);
        late.supersedes = Some(id(1));
        let page = assemble(&lineage(vec![step(1)], vec![late, a, early]));
        assert_eq!(struck(&page), vec![(id(1), id(9))]);
        assert_eq!(
            page.steps[0].entries[0].corrected,
            Some(Correction {
                by: id(9),
                at: t(5)
            })
        );
        // Both correctors stay current.
        assert_eq!(page.steps[0].status, StepStatus::Done);
    }

    #[test]
    fn a_step_with_no_actual_is_pending_and_several_current_actuals_all_show() {
        let page = assemble(&lineage(
            vec![step(1), step(2)],
            vec![actual(1, Some(1), 1), actual(2, Some(1), 2)],
        ));
        assert_eq!(page.steps[0].status, StepStatus::Done);
        assert_eq!(page.steps[0].entries.len(), 2);
        assert_eq!(page.steps[1].status, StepStatus::Pending);
        assert!(page.steps[1].entries.is_empty());
    }

    #[test]
    fn a_cycle_or_a_self_supersession_never_strikes_every_member() {
        let mut a = actual(1, Some(1), 1);
        a.supersedes = Some(id(2));
        let mut b = actual(2, Some(1), 2);
        b.supersedes = Some(id(1));
        let mut c = actual(3, Some(2), 3);
        c.supersedes = Some(id(3));
        let page = assemble(&lineage(vec![step(1), step(2)], vec![a, b, c]));
        // Only the earlier member of the cycle is struck.
        assert_eq!(struck(&page), vec![(id(1), id(2))]);
        assert_eq!(page.steps[0].status, StepStatus::Done);
        assert_eq!(page.steps[1].status, StepStatus::Done);
    }

    #[test]
    fn a_supersedes_naming_a_claim_off_the_page_strikes_nothing() {
        let mut a = actual(1, Some(1), 1);
        a.supersedes = Some(id(99));
        let page = assemble(&lineage(vec![step(1)], vec![a]));
        assert!(struck(&page).is_empty());
        assert_eq!(page.steps[0].status, StepStatus::Done);
    }

    #[test]
    fn an_earlier_claim_cannot_correct_a_later_one() {
        let b = actual(2, Some(1), 2);
        let mut a = actual(1, Some(1), 1);
        a.supersedes = Some(id(2));
        let page = assemble(&lineage(vec![step(1)], vec![a, b]));
        assert!(struck(&page).is_empty());
    }

    #[test]
    fn unplanned_actuals_are_listed_not_dropped() {
        let mut off_plan = actual(2, Some(7), 2);
        off_plan.deviated = true;
        off_plan.deviation_reason = Some("extra wash".into());
        let page = assemble(&lineage(vec![step(1)], vec![actual(1, None, 1), off_plan]));
        let ids: Vec<Uuid> = page.unplanned.iter().map(|e| e.claim_id).collect();
        assert_eq!(ids, vec![id(1), id(2)]);
        assert_eq!(page.steps[0].status, StepStatus::Pending);
        assert_eq!(page.deviations[0].step_index, None);
        assert!(page.to_markdown().contains("- Unplanned ["));
    }

    #[test]
    fn sign_off_keeps_only_this_pages_claims_and_verification_is_never_inferred() {
        let mut l = lineage(vec![step(1)], vec![actual(1, Some(1), 1)]);
        let sign = |claim: u128, verified: Option<bool>| SignOff {
            claim_id: id(claim),
            signer: "Reviewer".into(),
            signature_meaning: "approved".into(),
            signed_at: t(30),
            verified,
        };
        l.countersignatures = vec![sign(1, None), sign(1001, Some(false)), sign(77, Some(true))];
        let page = assemble(&l);
        assert_eq!(page.sign_offs, vec![sign(1, None), sign(1001, Some(false))]);
        let md = page.to_markdown();
        assert!(!md.contains("signature verified"), "{md}");
        assert!(md.contains("signature FAILED verification"));
        l.countersignatures.clear();
        assert!(assemble(&l).to_markdown().contains("Not countersigned."));
    }

    #[test]
    fn free_text_cannot_become_html_or_a_link_and_cites_stay_plain() {
        let mut a = actual(1, Some(1), 1);
        a.content = "<img src=x onerror=alert(1)> [open](javascript:alert(1)) &lt;".into();
        a.author = "<b>A</b>".into();
        let mut b = actual(2, Some(1), 2);
        b.supersedes = Some(id(1));
        b.deviated = true;
        b.deviation_reason = Some("<script>x</script>".into());
        let mut l = lineage(vec![step(1)], vec![a, b]);
        l.canonical_name = "<i>name</i>".into();
        l.goal = "`code` *em* _em_".into();
        l.countersignatures = vec![SignOff {
            claim_id: id(2),
            signer: "[R](javascript:x)".into(),
            signature_meaning: "<u>ok</u>".into(),
            signed_at: t(30),
            verified: None,
        }];
        let page = assemble(&l);
        let md = page.to_markdown();
        // No raw tag and no link opener from free text anywhere on the page;
        // the only raw `<` is the page's own `<br>`.
        assert_eq!(md.replace("<br>", "").matches('<').count(), 0, "{md}");
        assert!(!md.replace("\\]", "").contains("]("), "{md}");
        assert!(md.contains(
            "~~2026-01-02 09:01 UTC &lt;b&gt;A&lt;/b&gt;: &lt;img src=x onerror=alert(1)&gt; \\[open\\](javascript:alert(1)) &amp;lt; [00000000]~~"
        ), "{md}");
        assert!(md.contains("# Lab notebook: &lt;i&gt;name&lt;/i&gt; (generation 0)"));
        assert!(
            md.contains("| Goal | \\`code\\` \\*em\\* \\_em\\_ |"),
            "{md}"
        );
        assert!(
            md.contains("- Step 1 [00000000]: &lt;script&gt;x&lt;/script&gt;"),
            "{md}"
        );
        assert!(md.contains(
            "- Countersigned (&lt;u&gt;ok&lt;/u&gt;) by \\[R\\](javascript:x) at 2026-01-02 09:30 UTC on [00000000]."
        ), "{md}");
        // The structure's own cites and strike stay raw.
        assert!(md.contains("(corrected 2026-01-02 09:02 UTC by [00000000])"));
        // The plain-text helpers (the PDF's input) are not escaped.
        assert!(entry_text(&page.steps[0].entries[0]).contains("<img src=x"));
        assert_eq!(page.title(), "Lab notebook: <i>name</i> (generation 0)");
    }

    #[test]
    fn free_text_cannot_break_the_table_or_open_a_strike_through() {
        let mut a = actual(1, Some(1), 1);
        a.content = "pH 7|8\nnext ~~line~~ a\\b".into();
        let page = assemble(&lineage(vec![step(1)], vec![a]));
        let md = page.to_markdown();
        let row = md
            .lines()
            .find(|l| l.starts_with("| 1 |"))
            .expect("step row");
        assert!(row.contains(r"pH 7\|8<br>next \~\~line\~\~ a\\b"), "{row}");
        // Four cells: five unescaped bars.
        let bars = row
            .replace(r"\\", "")
            .replace(r"\|", "")
            .matches('|')
            .count();
        assert_eq!(bars, 5, "{row}");
    }
}
