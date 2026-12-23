use axum::extract::{Query, State};
use axum::http::header;
use axum::response::IntoResponse;
use axum::routing::get;
use axum::{Extension, Router};
use chrono::{NaiveDate, TimeZone, Utc};
use epigraph_crypto::ContentHasher;
use printpdf::*;
use serde::Deserialize;
use sqlx::Row;
use uuid::Uuid;

use crate::errors::ApiError;
use crate::pdf_text::{wrap, Font, Fonts};
use crate::state::ElnState;

#[derive(Deserialize)]
pub struct ExportParams {
    pub from: NaiveDate,
    pub to: NaiveDate,
    pub agent_id: Option<Uuid>,
    pub label: Option<String>,
}

struct ClaimEntry {
    id: Uuid,
    content: String,
    truth_value: f64,
    labels: Vec<String>,
    created_at: chrono::DateTime<Utc>,
    agent_name: String,
    /// No longer current: superseded, retracted or a duplicate.
    retired: bool,
}

/// The line printed under a retired entry's header. A notebook keeps such an
/// entry, but a reader must not take it for the current record.
const RETIRED_MARK: &str = "RETIRED: superseded, retracted or a duplicate; not the current record";

/// The width of a text line: A4 less the two margins.
const TEXT_WIDTH: f32 = 170.0;

fn render_header(
    layer: &PdfLayerReference,
    params: &ExportParams,
    entry_count: usize,
    fonts: &Fonts,
    margin_left: Mm,
    y: &mut Mm,
) {
    layer.use_text(
        "EpiScience Lab Notebook",
        16.0,
        margin_left,
        *y,
        fonts.get(Font::Bold),
    );
    *y -= Mm(8.0);

    let period_text = format!(
        "Period: {} to {} | Entries: {}",
        params.from, params.to, entry_count
    );
    layer.use_text(
        &period_text,
        10.0,
        margin_left,
        *y,
        fonts.get(Font::Regular),
    );
    *y -= Mm(5.0);

    let gen_time = format!("Generated: {}", Utc::now().format("%Y-%m-%d %H:%M:%S UTC"));
    layer.use_text(&gen_time, 10.0, margin_left, *y, fonts.get(Font::Regular));
    *y -= Mm(7.0);
}

fn new_page_if_needed(
    doc: &PdfDocumentReference,
    layer: &mut PdfLayerReference,
    y: &mut Mm,
    threshold: Mm,
    margin_top: Mm,
) {
    if *y < threshold {
        let (pg, ly) = doc.add_page(Mm(210.0), Mm(297.0), "Layer 1");
        *layer = doc.get_page(pg).get_layer(ly);
        *y = margin_top;
    }
}

#[allow(clippy::too_many_arguments)]
fn render_entry(
    layer: &mut PdfLayerReference,
    doc: &PdfDocumentReference,
    entry: &ClaimEntry,
    fonts: &Fonts,
    margin_left: Mm,
    y: &mut Mm,
    page_bottom: Mm,
    margin_top: Mm,
) {
    // Timestamp + author (bold)
    let header = format!(
        "{} — {}",
        entry.created_at.format("%Y-%m-%d %H:%M:%S UTC"),
        entry.agent_name
    );
    for hl in &wrap(&header, Font::Bold, 10.0, TEXT_WIDTH) {
        new_page_if_needed(doc, layer, y, page_bottom, margin_top);
        layer.use_text(hl, 10.0, margin_left, *y, fonts.get(Font::Bold));
        *y -= Mm(5.0);
    }

    if entry.retired {
        for rl in &wrap(RETIRED_MARK, Font::Bold, 9.0, TEXT_WIDTH) {
            new_page_if_needed(doc, layer, y, page_bottom, margin_top);
            layer.use_text(rl, 9.0, margin_left, *y, fonts.get(Font::Bold));
            *y -= Mm(4.0);
        }
    }

    // Claim ID + truth value + labels (mono)
    let labels_str = if entry.labels.is_empty() {
        String::from("none")
    } else {
        entry.labels.join(", ")
    };
    let meta = format!(
        "ID: {} | TV: {:.3} | Labels: {}",
        entry.id, entry.truth_value, labels_str
    );
    for ml in &wrap(&meta, Font::Mono, 8.0, TEXT_WIDTH) {
        new_page_if_needed(doc, layer, y, page_bottom, margin_top);
        layer.use_text(ml, 8.0, margin_left, *y, fonts.get(Font::Mono));
        *y -= Mm(4.0);
    }

    // Content (regular), wrapped
    for cl in &wrap(&entry.content, Font::Regular, 9.0, TEXT_WIDTH) {
        new_page_if_needed(doc, layer, y, page_bottom, margin_top);
        layer.use_text(cl, 9.0, margin_left, *y, fonts.get(Font::Regular));
        *y -= Mm(4.0);
    }

    // Spacing between entries
    *y -= Mm(4.0);
}

/// The most claims one export holds. A larger selection is refused, never cut:
/// the header states the whole period and the hash covers every entry.
const EXPORT_MAX_ROWS: usize = 1000;

async fn export_notebook_pdf(
    State(state): State<ElnState>,
    Extension(viewer): Extension<crate::middleware::CallerViewer>,
    Query(params): Query<ExportParams>,
) -> Result<impl IntoResponse, ApiError> {
    let from_dt = params
        .from
        .and_hms_opt(0, 0, 0)
        .ok_or_else(|| ApiError::Validation("invalid 'from' date".into()))
        .map(|dt| Utc.from_utc_datetime(&dt))?;

    // The start of the day after 'to', exclusive: all of the last day counts.
    let end_dt = params
        .to
        .succ_opt()
        .and_then(|d| d.and_hms_opt(0, 0, 0))
        .ok_or_else(|| ApiError::Validation("invalid 'to' date".into()))
        .map(|dt| Utc.from_utc_datetime(&dt))?;

    if params.from > params.to {
        return Err(ApiError::Validation(
            "'from' must be before or equal to 'to'".into(),
        ));
    }

    if (params.to - params.from).num_days() > 365 {
        return Err(ApiError::Validation(
            "date range cannot exceed 365 days".into(),
        ));
    }

    // Read AS the caller: the kernel's visibility splice exports exactly the
    // claims the kernel would show it. The optional `agent_id` query
    // parameter only narrows that set (by author).
    let mut conn = state.db.read_as(&viewer).await?;
    let sql = viewer.splice(
        r#"
        SELECT c.id, c.content, c.agent_id, c.truth_value, c.labels, c.created_at,
               NOT c.is_current AS retired,
               COALESCE(a.display_name, c.agent_id::text) AS agent_name
        FROM claims c
        LEFT JOIN agents a ON a.id = c.agent_id
        WHERE c.created_at >= $1 AND c.created_at < $2
          AND ($3::uuid IS NULL OR c.agent_id = $3)
          AND ($4::text IS NULL OR c.labels @> ARRAY[$4::text])
          /* {VISIBILITY:c} */
        ORDER BY c.created_at ASC
        LIMIT $5
        "#,
        6,
    );
    let mut q = sqlx::query(&sql)
        .bind(from_dt)
        .bind(end_dt)
        .bind(params.agent_id)
        .bind(params.label.as_deref())
        .bind(EXPORT_MAX_ROWS as i64 + 1);
    if let Some(groups) = viewer.group_bind() {
        q = q.bind(groups);
    }
    let rows = q
        .fetch_all(&mut *conn)
        .await
        .map_err(|e| ApiError::Internal(format!("query failed: {e}")))?;
    drop(conn);
    if rows.len() > EXPORT_MAX_ROWS {
        return Err(ApiError::Validation(format!(
            "more than {EXPORT_MAX_ROWS} claims match, the most one export holds; \
             narrow the dates, or add 'agent_id' or 'label'"
        )));
    }

    let entries: Vec<ClaimEntry> = rows
        .iter()
        .map(|row| {
            let labels: Vec<String> = row.get("labels");
            ClaimEntry {
                id: row.get("id"),
                content: row.get("content"),
                truth_value: row.get("truth_value"),
                labels,
                created_at: row.get("created_at"),
                agent_name: row.get("agent_name"),
                retired: row.get("retired"),
            }
        })
        .collect();

    // Build integrity hash over all content
    let mut hash_input = String::new();
    for entry in &entries {
        hash_input.push_str(&entry.id.to_string());
        hash_input.push_str(&entry.content);
        hash_input.push_str(&entry.truth_value.to_string());
        hash_input.push_str(&entry.created_at.to_rfc3339());
        if entry.retired {
            hash_input.push_str(RETIRED_MARK);
        }
    }
    let content_hash = ContentHasher::hash(hash_input.as_bytes());
    let hash_hex = hex::encode(content_hash);

    // Generate PDF
    let (doc, page1, layer1) =
        PdfDocument::new("EpiScience Lab Notebook", Mm(210.0), Mm(297.0), "Layer 1");

    let fonts = Fonts::embed(&doc).map_err(ApiError::Internal)?;

    let page_width = Mm(210.0);
    let margin_left = Mm(20.0);
    let margin_right = Mm(20.0);
    let margin_top = Mm(277.0); // 297 - 20
    let page_bottom = Mm(30.0);

    let mut y = margin_top;
    let mut layer = doc.get_page(page1).get_layer(layer1);

    // --- Header ---
    render_header(&layer, &params, entries.len(), &fonts, margin_left, &mut y);

    // Separator line
    let line = Line {
        points: vec![
            (Point::new(margin_left, y), false),
            (Point::new(page_width - margin_right, y), false),
        ],
        is_closed: false,
    };
    layer.set_outline_thickness(0.5);
    layer.add_line(line);
    y -= Mm(7.0);

    // --- Entries ---
    for entry in &entries {
        new_page_if_needed(&doc, &mut layer, &mut y, Mm(50.0), margin_top);
        render_entry(
            &mut layer,
            &doc,
            entry,
            &fonts,
            margin_left,
            &mut y,
            page_bottom,
            margin_top,
        );
    }

    // --- Footer: BLAKE3 integrity hash ---
    new_page_if_needed(&doc, &mut layer, &mut y, Mm(40.0), margin_top);

    y -= Mm(5.0);
    let sep_line = Line {
        points: vec![
            (Point::new(margin_left, y), false),
            (Point::new(page_width - margin_right, y), false),
        ],
        is_closed: false,
    };
    layer.set_outline_thickness(0.5);
    layer.add_line(sep_line);
    y -= Mm(6.0);

    let hash_label = format!("BLAKE3 Integrity Hash: {}", hash_hex);
    layer.use_text(&hash_label, 7.0, margin_left, y, fonts.get(Font::Mono));

    // Save PDF to bytes
    let pdf_bytes = doc
        .save_to_bytes()
        .map_err(|e| ApiError::Internal(format!("PDF generation failed: {e}")))?;

    let headers = [
        (header::CONTENT_TYPE, "application/pdf".to_string()),
        (
            header::CONTENT_DISPOSITION,
            format!(
                "attachment; filename=\"notebook_{}_{}.pdf\"",
                params.from, params.to
            ),
        ),
        (header::HeaderName::from_static("x-content-hash"), hash_hex),
    ];

    Ok((headers, pdf_bytes))
}

pub fn router(state: ElnState) -> Router {
    Router::new()
        .route("/api/v1/eln/export/notebook.pdf", get(export_notebook_pdf))
        .with_state(state)
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::NaiveDate;

    /// A claim's text, its author and its labels reach the PDF as written.
    /// Kills: a built-in font (Windows-1252 only) on any of the three.
    #[test]
    fn an_entry_prints_its_scientific_symbols() {
        use crate::pdf_text::tests::{extract, SYMBOLS};
        let (doc, page, layer) = PdfDocument::new("t", Mm(210.0), Mm(297.0), "Layer 1");
        let fonts = Fonts::embed(&doc).unwrap();
        let mut layer = doc.get_page(page).get_layer(layer);
        let entry = ClaimEntry {
            id: Uuid::nil(),
            content: format!("{SYMBOLS} 水"),
            truth_value: 0.5,
            labels: vec!["β-sheet".into()],
            created_at: Utc::now(),
            agent_name: "Zoë Łuk".into(),
            retired: false,
        };
        let mut y = Mm(277.0);
        render_entry(
            &mut layer,
            &doc,
            &entry,
            &fonts,
            Mm(20.0),
            &mut y,
            Mm(30.0),
            Mm(277.0),
        );
        let text = extract(&doc.save_to_bytes().unwrap()).join(" ");
        for want in [
            &format!("{SYMBOLS} [U+6C34]"),
            "Labels: β-sheet",
            "— Zoë Łuk",
        ] {
            assert!(text.contains(want), "{want:?} not in {text:?}");
        }
    }

    fn entry(content: &str) -> ClaimEntry {
        ClaimEntry {
            id: Uuid::nil(),
            content: content.into(),
            truth_value: 0.5,
            labels: vec![],
            created_at: Utc::now(),
            agent_name: "A".into(),
            retired: false,
        }
    }

    fn render(e: &ClaimEntry) -> Vec<u8> {
        let (doc, page, layer) = PdfDocument::new("t", Mm(210.0), Mm(297.0), "Layer 1");
        let fonts = Fonts::embed(&doc).unwrap();
        let mut layer = doc.get_page(page).get_layer(layer);
        let mut y = Mm(277.0);
        render_entry(
            &mut layer,
            &doc,
            e,
            &fonts,
            Mm(20.0),
            &mut y,
            Mm(30.0),
            Mm(277.0),
        );
        doc.save_to_bytes().unwrap()
    }

    /// A retired claim says so on the page, above its text; a current one does
    /// not. Kills: the mark dropped, printed on every entry, or put last.
    #[test]
    fn a_retired_entry_is_marked() {
        use crate::pdf_text::tests::extract;
        let mut e = entry("the old reading");
        assert!(!extract(&render(&e)).join(" ").contains("RETIRED"));
        e.retired = true;
        let text = extract(&render(&e)).join(" ");
        let mark = text.find(RETIRED_MARK).expect("the mark is printed");
        assert!(mark < text.find("the old reading").expect("the text is kept"));
    }

    /// 500 characters without a space, in the text, the author and a label,
    /// stay between the margins with none lost. Kills: a line broken only at
    /// spaces, for any of the three.
    #[test]
    fn a_long_unbroken_string_stays_inside_the_margins() {
        use crate::pdf_text::{tests::extract, width};
        let mut e = entry(&"W".repeat(500));
        e.agent_name = "M".repeat(500);
        e.labels = vec!["Q".repeat(500)];
        let lines = extract(&render(&e));
        for (ch, font, size) in [
            ('W', Font::Regular, 9.0),
            ('M', Font::Bold, 10.0),
            ('Q', Font::Mono, 8.0),
        ] {
            let of: Vec<&String> = lines.iter().filter(|l| l.contains(ch)).collect();
            let printed: usize = of.iter().map(|l| l.matches(ch).count()).sum();
            assert_eq!(printed, 500, "{ch}");
            for l in of {
                // Every line starts at the left margin (20 mm).
                assert!(20.0 + width(l, font, size) <= 190.0 + 1e-3, "{l}");
            }
        }
    }

    #[test]
    fn test_date_range_guard() {
        // 366-day range should be > 365
        let from = NaiveDate::from_ymd_opt(2024, 1, 1).unwrap();
        let to = NaiveDate::from_ymd_opt(2025, 1, 2).unwrap();
        assert!((to - from).num_days() > 365);
    }
}
