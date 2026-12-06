//! The plan-vs-actual notebook page for a SYNTHETIC lineage shaped like a
//! wet-lab PEGylation run (`fixtures/notebook_mpeg5000_lineage.json`),
//! compared byte for byte with `fixtures/notebook_mpeg5000_page.md`.
//!
//! The golden page was written by hand from the page format documented in
//! `episcience_core::notebook::page`, before the renderer existed, so it is
//! not the renderer's own output read back. The fixture holds every step
//! status (done, deviation, pending), one supersede-chain correction (struck
//! through and dated by the correcting claim), one unplanned actual and one
//! countersignature. Its ids, times and role labels are invented.

use chrono::{DateTime, TimeZone, Utc};
use episcience_core::notebook::page::{NotebookLineage, NotebookPage, StepStatus};

const LINEAGE: &str = include_str!("fixtures/notebook_mpeg5000_lineage.json");
const GOLDEN: &str = include_str!("fixtures/notebook_mpeg5000_page.md");

fn generated_at() -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 10, 10, 12, 0, 0).unwrap()
}

fn page() -> NotebookPage {
    let lineage: NotebookLineage = serde_json::from_str(LINEAGE).expect("fixture parses");
    NotebookPage::assemble(&lineage, generated_at())
}

#[test]
fn mpeg5000_lineage_renders_the_golden_page() {
    let rendered = page().to_markdown();
    if rendered != GOLDEN {
        // Print a line diff: the first differing line is what a reviewer needs.
        for (i, (got, want)) in rendered.lines().zip(GOLDEN.lines()).enumerate() {
            if got != want {
                panic!(
                    "golden page differs at line {}:\n  got:  {got}\n  want: {want}",
                    i + 1
                );
            }
        }
        panic!(
            "golden page differs in length: got {} lines, want {}",
            rendered.lines().count(),
            GOLDEN.lines().count()
        );
    }
}

#[test]
fn mpeg5000_lineage_has_every_step_status_and_one_correction() {
    let page = page();
    let statuses: Vec<(u32, StepStatus)> = page
        .steps
        .iter()
        .map(|s| (s.step_index, s.status))
        .collect();
    assert_eq!(
        statuses,
        vec![
            (1, StepStatus::Done),
            (2, StepStatus::Done),
            (3, StepStatus::Deviation),
            (4, StepStatus::Done),
            (5, StepStatus::Pending),
        ]
    );
    let struck: Vec<_> = page
        .steps
        .iter()
        .flat_map(|s| s.entries.iter())
        .chain(page.unplanned.iter())
        .filter_map(|e| e.corrected.as_ref().map(|c| (e.claim_id, c)))
        .collect();
    assert_eq!(struck.len(), 1, "exactly one struck-through entry");
    let (struck_id, correction) = struck[0];
    assert_eq!(
        struck_id.to_string(),
        "ac000003-0000-4000-8000-000000000000"
    );
    assert_eq!(
        correction.by.to_string(),
        "ac000004-0000-4000-8000-000000000000"
    );
    // Dated by the CORRECTING claim, not by the original entry.
    assert_eq!(
        correction.at,
        Utc.with_ymd_and_hms(2026, 10, 9, 10, 15, 0).unwrap()
    );
    assert_eq!(page.unplanned.len(), 1);
    assert_eq!(page.sign_offs.len(), 1);
}
