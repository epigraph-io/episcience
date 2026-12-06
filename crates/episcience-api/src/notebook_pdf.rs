//! PDF export of a plan-vs-actual notebook page
//! ([`episcience_core::notebook::page::NotebookPage`]).
//!
//! Rendering runs in two steps so the page's geometry can be tested without
//! parsing a PDF: [`layout`] turns the page into a list of [`DrawOp`]s (text
//! lines, rules and strike-through lines, on A4 pages, in millimetres), and
//! [`render_pdf`] only draws those ops with printpdf. The PDF carries the
//! same content as the Markdown page, with a corrected entry struck through
//! by a line across it, and ends with the BLAKE3 hash of the Markdown page so
//! the two formats can be matched.

use epigraph_crypto::ContentHasher;
use episcience_core::notebook::page::{
    correction_note, deviation_line, entry_text, sign_off_line, NotebookPage, PageEntry,
};
use printpdf::{BuiltinFont, Line, Mm, PdfDocument, PdfLayerReference, Point};

use crate::routes::export::wrap_text;

const PAGE_WIDTH: f32 = 210.0;
const PAGE_HEIGHT: f32 = 297.0;
const MARGIN_LEFT: f32 = 20.0;
const MARGIN_RIGHT: f32 = 20.0;
/// The first baseline on a page.
const TOP: f32 = 277.0;
/// No baseline is placed below this; the next line starts a new page.
const BOTTOM: f32 = 25.0;
/// The indent of a step's plan and actual lines.
const INDENT: f32 = 5.0;
const PT_TO_MM: f32 = 0.352_778;
/// The average glyph width the line wrapper assumes, in ems: a little more
/// than [`estimated_width`]'s half em, so capitals and bold text still fit.
const WRAP_EM: f32 = 0.55;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Font {
    Regular,
    Bold,
    Mono,
}

/// One drawing operation; coordinates are millimetres from the bottom-left
/// corner of page `page` (0-based).
#[derive(Debug, Clone, PartialEq)]
pub enum DrawOp {
    Text {
        page: usize,
        x: f32,
        y: f32,
        size: f32,
        font: Font,
        text: String,
    },
    /// A horizontal separator.
    Rule {
        page: usize,
        x1: f32,
        x2: f32,
        y: f32,
    },
    /// A line through a struck-through text line.
    Strike {
        page: usize,
        x1: f32,
        x2: f32,
        y: f32,
    },
}

/// The estimated width of `text` at `size` points, in millimetres. printpdf
/// 0.7's builtin fonts expose no glyph metrics, so this takes half an em per
/// character (close to Helvetica's average) and is capped at the right
/// margin.
pub fn estimated_width(text: &str, size: f32, x: f32) -> f32 {
    let w = text.chars().count() as f32 * size * 0.5 * PT_TO_MM;
    w.min(PAGE_WIDTH - MARGIN_RIGHT - x)
}

/// How many characters fit on one line from `x` to the right margin at
/// `size` points (at least one).
pub fn line_capacity(size: f32, x: f32) -> usize {
    let per_char = size * WRAP_EM * PT_TO_MM;
    (((PAGE_WIDTH - MARGIN_RIGHT - x) / per_char).floor() as usize).max(1)
}

/// Wrap `text` to at most `max` characters a line: at spaces where it can,
/// and a word longer than a line (a SMILES string, a sequence, a URL) is
/// split on character boundaries, so no text runs off the page.
pub fn wrap_to(text: &str, max: usize) -> Vec<String> {
    // `wrap_text` measures bytes, so a line longer than `max` characters is
    // a single word.
    wrap_text(text, max)
        .into_iter()
        .flat_map(|line| {
            let chars: Vec<char> = line.chars().collect();
            if chars.len() <= max {
                vec![line]
            } else {
                chars.chunks(max).map(|c| c.iter().collect()).collect()
            }
        })
        .collect()
}

/// How far above the baseline a strike-through line runs: about half the
/// x-height of the font at `size` points.
pub fn strike_rise(size: f32) -> f32 {
    size * 0.3 * PT_TO_MM
}

struct Cursor {
    page: usize,
    y: f32,
    ops: Vec<DrawOp>,
}

impl Cursor {
    /// Place one text line (starting a new page when the current one is
    /// full) and return the op's index.
    fn text(&mut self, x: f32, size: f32, font: Font, text: String, advance: f32) -> usize {
        if self.y < BOTTOM {
            self.page += 1;
            self.y = TOP;
        }
        self.ops.push(DrawOp::Text {
            page: self.page,
            x,
            y: self.y,
            size,
            font,
            text,
        });
        self.y -= advance;
        self.ops.len() - 1
    }

    fn wrapped(&mut self, x: f32, size: f32, font: Font, text: &str, advance: f32) -> Vec<usize> {
        wrap_to(text, line_capacity(size, x))
            .into_iter()
            .map(|line| self.text(x, size, font, line, advance))
            .collect()
    }

    fn strike(&mut self, text_op: usize) {
        if let DrawOp::Text {
            page,
            x,
            y,
            size,
            ref text,
            ..
        } = self.ops[text_op]
        {
            let x2 = x + estimated_width(text, size, x);
            self.ops.push(DrawOp::Strike {
                page,
                x1: x,
                x2,
                y: y + strike_rise(size),
            });
        }
    }

    fn rule(&mut self) {
        self.y -= 2.0;
        self.ops.push(DrawOp::Rule {
            page: self.page,
            x1: MARGIN_LEFT,
            x2: PAGE_WIDTH - MARGIN_RIGHT,
            y: self.y,
        });
        self.y -= 6.0;
    }

    fn heading(&mut self, text: &str) {
        self.y -= 2.0;
        self.text(MARGIN_LEFT, 12.0, Font::Bold, text.to_string(), 6.0);
    }

    /// An actual: its text lines, each struck through when it was
    /// corrected, then the correction note (not struck).
    fn entry(&mut self, x: f32, e: &PageEntry) {
        let lines = self.wrapped(x, 9.0, Font::Regular, &entry_text(e), 4.5);
        if let Some(c) = &e.corrected {
            for op in lines {
                self.strike(op);
            }
            self.text(x, 8.0, Font::Regular, correction_note(c), 4.5);
        }
    }
}

/// Lay `page` out on A4 pages.
pub fn layout(page: &NotebookPage) -> Vec<DrawOp> {
    let mut c = Cursor {
        page: 0,
        y: TOP,
        ops: Vec::new(),
    };
    c.wrapped(MARGIN_LEFT, 16.0, Font::Bold, &page.title(), 8.0);
    for (field, value) in page.header_fields() {
        c.wrapped(
            MARGIN_LEFT,
            10.0,
            Font::Regular,
            &format!("{field}: {value}"),
            5.0,
        );
    }
    c.wrapped(MARGIN_LEFT, 10.0, Font::Regular, &page.summary(), 5.0);
    c.rule();

    c.heading("Plan vs actual");
    for row in &page.steps {
        c.y -= 1.5;
        c.text(
            MARGIN_LEFT,
            10.0,
            Font::Bold,
            format!("Step {} - {}", row.step_index, row.status.as_str()),
            5.0,
        );
        c.wrapped(
            MARGIN_LEFT + INDENT,
            9.0,
            Font::Regular,
            &format!("Plan: {}", row.plan_text),
            4.5,
        );
        if row.entries.is_empty() {
            c.text(
                MARGIN_LEFT + INDENT,
                9.0,
                Font::Regular,
                "Actual: -".into(),
                4.5,
            );
        } else {
            c.text(
                MARGIN_LEFT + INDENT,
                9.0,
                Font::Regular,
                "Actual:".into(),
                4.5,
            );
            for e in &row.entries {
                c.entry(MARGIN_LEFT + 2.0 * INDENT, e);
            }
        }
    }

    c.heading("Deviations");
    if page.deviations.is_empty() {
        c.text(
            MARGIN_LEFT,
            9.0,
            Font::Regular,
            "None recorded.".into(),
            4.5,
        );
    }
    for d in &page.deviations {
        c.wrapped(MARGIN_LEFT, 9.0, Font::Regular, &deviation_line(d), 4.5);
    }

    c.heading("Unplanned actuals");
    if page.unplanned.is_empty() {
        c.text(MARGIN_LEFT, 9.0, Font::Regular, "None.".into(), 4.5);
    }
    for e in &page.unplanned {
        c.entry(MARGIN_LEFT, e);
    }

    c.heading("Sign-off");
    if page.sign_offs.is_empty() {
        c.text(
            MARGIN_LEFT,
            9.0,
            Font::Regular,
            "Not countersigned.".into(),
            4.5,
        );
    }
    for s in &page.sign_offs {
        c.wrapped(MARGIN_LEFT, 9.0, Font::Regular, &sign_off_line(s), 4.5);
    }

    c.rule();
    let hash = hex::encode(ContentHasher::hash(page.to_markdown().as_bytes()));
    c.text(
        MARGIN_LEFT,
        7.0,
        Font::Mono,
        format!("BLAKE3 of the Markdown page: {hash}"),
        4.0,
    );
    c.ops
}

fn draw_line(layer: &PdfLayerReference, x1: f32, x2: f32, y: f32, thickness: f32) {
    layer.set_outline_thickness(thickness);
    layer.add_line(Line {
        points: vec![
            (Point::new(Mm(x1), Mm(y)), false),
            (Point::new(Mm(x2), Mm(y)), false),
        ],
        is_closed: false,
    });
}

/// The page as a PDF document.
pub fn render_pdf(page: &NotebookPage) -> Result<Vec<u8>, String> {
    let ops = layout(page);
    let (doc, page1, layer1) =
        PdfDocument::new(page.title(), Mm(PAGE_WIDTH), Mm(PAGE_HEIGHT), "Layer 1");
    let font = |f: BuiltinFont| {
        doc.add_builtin_font(f)
            .map_err(|e| format!("font error: {e}"))
    };
    let regular = font(BuiltinFont::Helvetica)?;
    let bold = font(BuiltinFont::HelveticaBold)?;
    let mono = font(BuiltinFont::Courier)?;

    let mut layers = vec![doc.get_page(page1).get_layer(layer1)];
    let mut layer_for = |n: usize| {
        while layers.len() <= n {
            let (pg, ly) = doc.add_page(Mm(PAGE_WIDTH), Mm(PAGE_HEIGHT), "Layer 1");
            layers.push(doc.get_page(pg).get_layer(ly));
        }
        layers[n].clone()
    };
    for op in &ops {
        match op {
            DrawOp::Text {
                page,
                x,
                y,
                size,
                font,
                text,
            } => {
                let f = match font {
                    Font::Regular => &regular,
                    Font::Bold => &bold,
                    Font::Mono => &mono,
                };
                layer_for(*page).use_text(text.as_str(), *size, Mm(*x), Mm(*y), f);
            }
            DrawOp::Rule { page, x1, x2, y } => draw_line(&layer_for(*page), *x1, *x2, *y, 0.5),
            DrawOp::Strike { page, x1, x2, y } => draw_line(&layer_for(*page), *x1, *x2, *y, 0.6),
        }
    }
    doc.save_to_bytes()
        .map_err(|e| format!("PDF generation failed: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::{TimeZone, Utc};
    use episcience_core::notebook::page::{ActualClaim, NotebookLineage, PlannedStep};
    use uuid::Uuid;

    const LINEAGE: &str =
        include_str!("../../episcience-core/tests/fixtures/notebook_mpeg5000_lineage.json");

    fn fixture() -> NotebookLineage {
        serde_json::from_str(LINEAGE).expect("fixture parses")
    }

    fn assemble(l: &NotebookLineage) -> NotebookPage {
        NotebookPage::assemble(l, Utc.with_ymd_and_hms(2026, 10, 10, 12, 0, 0).unwrap())
    }

    fn texts(ops: &[DrawOp]) -> Vec<&str> {
        ops.iter()
            .filter_map(|op| match op {
                DrawOp::Text { text, .. } => Some(text.as_str()),
                _ => None,
            })
            .collect()
    }

    fn strikes(ops: &[DrawOp]) -> Vec<&DrawOp> {
        ops.iter()
            .filter(|op| matches!(op, DrawOp::Strike { .. }))
            .collect()
    }

    /// The text op a strike runs through: same page, x from its start, y the
    /// strike rise above its baseline, width its estimated width.
    fn struck_text<'a>(ops: &'a [DrawOp], strike: &DrawOp) -> Option<&'a str> {
        let DrawOp::Strike { page, x1, x2, y } = *strike else {
            return None;
        };
        ops.iter().find_map(|op| match op {
            DrawOp::Text {
                page: p,
                x,
                y: ty,
                size,
                text,
                ..
            } if *p == page
                && (*x - x1).abs() < 1e-4
                && (*ty + strike_rise(*size) - y).abs() < 1e-4
                && (x1 + estimated_width(text, *size, *x) - x2).abs() < 1e-4 =>
            {
                Some(text.as_str())
            }
            _ => None,
        })
    }

    #[test]
    fn the_fixture_pdf_strikes_exactly_the_corrected_entry_and_shows_every_status() {
        let ops = layout(&assemble(&fixture()));
        let all = texts(&ops);
        for line in [
            "Step 1 - done",
            "Step 2 - done",
            "Step 3 - deviation",
            "Step 4 - done",
            "Step 5 - pending",
        ] {
            assert!(all.contains(&line), "missing {line:?}");
        }
        let s = strikes(&ops);
        assert_eq!(s.len(), 1, "one strike-through line");
        assert_eq!(
            struck_text(&ops, s[0]),
            Some(
                "2026-10-09 09:40 UTC Experimenter A: Stirred 30 min at room temperature. \
                 [ac000003]"
            )
        );
        // The dated note follows the struck line and is not itself struck.
        assert!(all.contains(&"(corrected 2026-10-09 10:15 UTC by [ac000004])"));
        // The sign-off line reads whole (joined, in case it wraps).
        assert!(all.join(" ").contains(
            "Countersigned (witnessed) by Reviewer at 2026-10-09 11:00 UTC on [ac000004]; \
             signature verified."
        ));
        assert!(all
            .iter()
            .any(|t| t.starts_with("BLAKE3 of the Markdown page: ")));
    }

    #[test]
    fn a_long_page_breaks_and_a_strike_stays_on_its_lines_page() {
        let t = |m: i64| {
            Utc.with_ymd_and_hms(2026, 1, 2, 0, 0, 0).unwrap() + chrono::Duration::minutes(m)
        };
        let n = 60u32;
        let plan = (1..=n)
            .map(|i| PlannedStep {
                step_index: i,
                claim_id: Uuid::from_u128(1000 + u128::from(i)),
                text: format!("plan step {i}"),
            })
            .collect();
        let mut actuals: Vec<ActualClaim> = (1..=n)
            .map(|i| ActualClaim {
                claim_id: Uuid::from_u128(u128::from(i)),
                step_index: Some(i),
                content: format!("did step {i}"),
                recorded_at: t(i64::from(i)),
                author: "Experimenter A".into(),
                deviated: false,
                deviation_reason: None,
                supersedes: None,
            })
            .collect();
        actuals.push(ActualClaim {
            claim_id: Uuid::from_u128(999),
            step_index: Some(n),
            content: "redid the last step".into(),
            recorded_at: t(500),
            author: "Experimenter A".into(),
            deviated: false,
            deviation_reason: None,
            supersedes: Some(Uuid::from_u128(u128::from(n))),
        });
        let mut l = fixture();
        l.plan = plan;
        l.actuals = actuals;
        l.countersignatures.clear();
        let ops = layout(&assemble(&l));

        let mut last_page = 0;
        for op in &ops {
            let (page, y) = match op {
                DrawOp::Text { page, y, .. }
                | DrawOp::Rule { page, y, .. }
                | DrawOp::Strike { page, y, .. } => (*page, *y),
            };
            assert!(page >= last_page, "pages run in order");
            last_page = page;
            assert!(
                (BOTTOM - 10.0..=TOP + 1.0).contains(&y),
                "{op:?} is off the page"
            );
        }
        assert!(last_page >= 1, "60 steps do not fit on one page");

        let s = strikes(&ops);
        assert_eq!(s.len(), 1);
        let DrawOp::Strike { page, .. } = *s[0] else {
            unreachable!()
        };
        assert!(page >= 1, "the corrected entry is past the first page");
        assert_eq!(
            struck_text(&ops, s[0]),
            Some("2026-01-02 01:00 UTC Experimenter A: did step 60 [00000000]")
        );
    }

    #[test]
    fn long_titles_and_unbroken_words_wrap_inside_the_margin_and_lose_nothing() {
        // A 70-character name (16pt bold title) and a 200-character word
        // with no space (a SMILES-like string) in a struck actual.
        let name = "a-long-canonical-workflow-name-for-the-pegylation-of-a-model-protein-v2";
        let word: String = "C(=O)OCCN".repeat(22).chars().take(200).collect();
        let mut l = fixture();
        l.canonical_name = name.into();
        l.actuals[2].content = format!("Used {word} as the linker.");
        let ops = layout(&assemble(&l));

        let right = PAGE_WIDTH - MARGIN_RIGHT;
        for op in &ops {
            if let DrawOp::Text { x, size, text, .. } = op {
                // Uncapped estimate: the cap in estimated_width would hide an
                // overflow.
                let w = text.chars().count() as f32 * size * 0.5 * PT_TO_MM;
                assert!(x + w <= right + 1e-3, "{text:?} runs past the margin");
            }
            if let DrawOp::Strike { x2, .. } = op {
                assert!(*x2 <= right + 1e-3);
            }
        }
        // Nothing is dropped: the name and the word survive across lines.
        let joined: String = texts(&ops).concat();
        assert!(joined.contains(name), "title text lost");
        assert!(joined.contains(&word), "long word lost");
        // Every line of the struck entry carries its own strike.
        let s = strikes(&ops);
        assert!(s.len() >= 3, "a 200-character word spans several lines");
        let struck: String = s.iter().filter_map(|op| struck_text(&ops, op)).collect();
        assert!(struck.contains(&word), "{struck}");
    }

    #[test]
    fn wrap_to_splits_only_words_longer_than_a_line() {
        assert_eq!(wrap_to("ab cd", 5), vec!["ab cd"]);
        assert_eq!(wrap_to("abcdefgh ij", 3), vec!["abc", "def", "gh", "ij"]);
        // Character boundaries, not bytes.
        assert_eq!(
            wrap_to("\u{b5}\u{b5}\u{b5}", 2),
            vec!["\u{b5}\u{b5}", "\u{b5}"]
        );
        assert_eq!(line_capacity(9.0, MARGIN_LEFT), 97);
        assert!(line_capacity(16.0, MARGIN_LEFT) < 60);
    }

    #[test]
    fn render_pdf_writes_a_pdf_document() {
        let bytes = render_pdf(&assemble(&fixture())).expect("renders");
        assert!(bytes.starts_with(b"%PDF-"), "PDF header");
        let tail = &bytes[bytes.len().saturating_sub(16)..];
        assert!(tail.windows(5).any(|w| w == b"%%EOF"), "PDF trailer");
    }
}
