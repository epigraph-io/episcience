//! Text for the PDF exports: the embedded fonts, what they can print, and
//! line breaking by real glyph widths.
//!
//! The PDF built-in fonts cover Windows-1252 only, and printpdf drops every
//! other character without a trace, which turns "10⁻³" into "10³". The exports
//! therefore embed DejaVu (`assets/fonts`), which covers Greek, Cyrillic,
//! super- and subscripts, arrows and mathematical operators. A visible
//! character it lacks (CJK, emoji; in the mono font also ℃, ℓ and ≪) is
//! printed as `[U+6C34]`, never dropped: see [`printable`].

use std::sync::OnceLock;

use printpdf::{IndirectFontRef, PdfDocumentReference};
use ttf_parser::Face;

pub const PT_TO_MM: f32 = 0.352_778;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Font {
    Regular,
    Bold,
    Mono,
}

impl Font {
    const ALL: [Self; 3] = [Self::Regular, Self::Bold, Self::Mono];

    fn bytes(self) -> &'static [u8] {
        match self {
            Self::Regular => include_bytes!("../assets/fonts/DejaVuSans.ttf"),
            Self::Bold => include_bytes!("../assets/fonts/DejaVuSans-Bold.ttf"),
            Self::Mono => include_bytes!("../assets/fonts/DejaVuSansMono.ttf"),
        }
    }

    fn face(self) -> &'static Face<'static> {
        static FACES: OnceLock<[Face<'static>; 3]> = OnceLock::new();
        &FACES.get_or_init(|| {
            Self::ALL.map(|f| Face::parse(f.bytes(), 0).expect("the bundled font parses"))
        })[self as usize]
    }

    /// Whether the font prints `ch`. Only the Basic Multilingual Plane counts:
    /// printpdf writes a malformed text map for a character beyond it.
    fn covers(self, ch: char) -> bool {
        u32::from(ch) <= 0xFFFF && self.face().glyph_index(ch).is_some()
    }

    /// The advance of `ch` in ems.
    fn advance(self, ch: char) -> f32 {
        let face = self.face();
        let units = face
            .glyph_index(ch)
            .and_then(|g| face.glyph_hor_advance(g))
            .unwrap_or(0);
        f32::from(units) / f32::from(face.units_per_em())
    }
}

/// The three fonts, added to one document.
pub struct Fonts([IndirectFontRef; 3]);

impl Fonts {
    /// # Errors
    /// printpdf refuses a font.
    pub fn embed(doc: &PdfDocumentReference) -> Result<Self, String> {
        let add = |f: Font| {
            doc.add_external_font(f.bytes())
                .map_err(|e| format!("font error: {e}"))
        };
        Ok(Self([
            add(Font::Regular)?,
            add(Font::Bold)?,
            add(Font::Mono)?,
        ]))
    }

    pub fn get(&self, font: Font) -> &IndirectFontRef {
        &self.0[font as usize]
    }
}

/// Whether `ch` has no width and no ink of its own: zero-width spaces and
/// joiners, writing-direction marks, invisible operators, variation selectors
/// and the byte order mark. Text pasted from a web page or a PDF carries them.
fn is_zero_width(ch: char) -> bool {
    matches!(
        ch,
        '\u{200B}'..='\u{200F}'
            | '\u{202A}'..='\u{202E}'
            | '\u{2060}'..='\u{2064}'
            | '\u{2066}'..='\u{2069}'
            | '\u{FE00}'..='\u{FE0F}'
            | '\u{FEFF}'
    )
}

/// `text` as `font` prints it: a control character becomes a space, a
/// zero-width one is left out, and a character the font lacks becomes its code
/// point in brackets, so a reader sees that something is missing and which
/// character it was.
pub fn printable(text: &str, font: Font) -> String {
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        if ch.is_control() {
            out.push(' ');
        } else if is_zero_width(ch) {
            // Nothing to print.
        } else if font.covers(ch) {
            out.push(ch);
        } else {
            out.push_str(&format!("[U+{:04X}]", u32::from(ch)));
        }
    }
    out
}

/// The width of `text` at `size` points, in millimetres.
pub fn width(text: &str, font: Font, size: f32) -> f32 {
    text.chars().map(|c| font.advance(c)).sum::<f32>() * size * PT_TO_MM
}

/// Break `text` into [`printable`] lines at most `max` millimetres wide: at
/// its own line ends, at spaces where it can, and inside a word only when the
/// word alone is wider than a line (a SMILES string, a sequence, a URL). An
/// empty line stays an empty line; runs of spaces become one.
pub fn wrap(text: &str, font: Font, size: f32, max: f32) -> Vec<String> {
    let mut lines = Vec::new();
    for paragraph in text.lines() {
        let paragraph = printable(paragraph, font);
        let mut line = String::new();
        let mut used = 0.0;
        let space = width(" ", font, size);
        for word in paragraph.split_whitespace() {
            let w = width(word, font, size);
            if !line.is_empty() {
                if used + space + w <= max {
                    line.push(' ');
                    line.push_str(word);
                    used += space + w;
                    continue;
                }
                lines.push(std::mem::take(&mut line));
                used = 0.0;
            }
            for ch in word.chars() {
                let c = font.advance(ch) * size * PT_TO_MM;
                if used + c > max && !line.is_empty() {
                    lines.push(std::mem::take(&mut line));
                    used = 0.0;
                }
                line.push(ch);
                used += c;
            }
        }
        lines.push(line);
    }
    lines
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use printpdf::lopdf::{content::Content, Document, Object};
    use std::collections::HashMap;

    /// The text a PDF reader extracts: every shown string, through its font's
    /// ToUnicode map, one line per string.
    pub(crate) fn extract(pdf: &[u8]) -> Vec<String> {
        let doc = Document::load_mem(pdf).expect("a PDF");
        let mut out = Vec::new();
        for page in doc.get_pages().into_values() {
            let resolve = |o: &Object| match o {
                Object::Reference(id) => doc.get_object(*id).unwrap().as_dict().unwrap().clone(),
                other => other.as_dict().unwrap().clone(),
            };
            let page_dict = doc.get_dictionary(page).unwrap();
            let resources = resolve(page_dict.get(b"Resources").unwrap());
            let maps: HashMap<Vec<u8>, HashMap<u16, char>> =
                resolve(resources.get(b"Font").unwrap())
                    .iter()
                    .map(|(name, font)| {
                        let (name, font) = (name.clone(), resolve(font));
                        let id = font.get(b"ToUnicode").unwrap().as_reference().unwrap();
                        let stream = doc.get_object(id).unwrap().as_stream().unwrap();
                        let bytes = stream
                            .decompressed_content()
                            .unwrap_or_else(|_| stream.content.clone());
                        let map = String::from_utf8(bytes)
                            .unwrap()
                            .lines()
                            .filter_map(|l| {
                                let (gid, ch) = l.trim().split_once(' ')?;
                                let hex = |s: &str| {
                                    let s = s.strip_prefix('<')?.strip_suffix('>')?;
                                    u32::from_str_radix(s, 16).ok()
                                };
                                Some((u16::try_from(hex(gid)?).ok()?, char::from_u32(hex(ch)?)?))
                            })
                            .collect();
                        (name, map)
                    })
                    .collect();
            let mut font = Vec::new();
            for op in Content::decode(&doc.get_page_content(page).unwrap())
                .unwrap()
                .operations
            {
                match (op.operator.as_str(), op.operands.as_slice()) {
                    ("Tf", [Object::Name(n), _]) => font = n.clone(),
                    ("Tj", [Object::String(s, _)]) => out.push(
                        s.chunks_exact(2)
                            .map(|b| maps[&font][&u16::from_be_bytes([b[0], b[1]])])
                            .collect(),
                    ),
                    _ => {}
                }
            }
        }
        out
    }

    /// Characters lab notes use, in every font of the exports.
    pub(crate) const SYMBOLS: &str =
        "k = 1.2×10⁻³ s⁻¹ ≥ −20 °C ± 0.5 Å, ΔG‡ ≈ −5 → λ ⇌ H₂O ∑ √ ∞ ∂ ∇ ∫ ħ é ž я \
         kᵢ aⱼ vᵣ nᵤ xᵥ Aᵀ xᵃ yᵇ zᶜ ﬁt ﬂow";

    #[test]
    fn every_font_prints_scientific_symbols() {
        for font in Font::ALL {
            assert_eq!(printable(SYMBOLS, font), SYMBOLS, "{font:?}");
        }
    }

    /// Kills: dropping what the font lacks, and letting a character beyond
    /// the BMP through.
    #[test]
    fn a_character_no_font_has_is_marked_not_dropped() {
        for font in Font::ALL {
            assert_eq!(
                printable("水 a\tb 🧪 𝔸", font),
                "[U+6C34] a b [U+1F9EA] [U+1D538]"
            );
        }
    }

    /// Kills: a zero-width character printed as a code, or passed on to a font
    /// that has a glyph for it.
    #[test]
    fn zero_width_characters_leave_no_trace() {
        for font in Font::ALL {
            assert_eq!(
                printable(
                    "\u{FEFF}a\u{200B}b\u{200D}c\u{200E}d\u{202A}e\u{2060}f\u{2069}g →\u{FE0F}",
                    font
                ),
                "abcdefg →",
                "{font:?}"
            );
        }
    }

    #[test]
    fn wrap_breaks_at_spaces_and_only_splits_a_word_wider_than_a_line() {
        // Mono: every character is as wide as the next.
        let em = width("x", Font::Mono, 10.0);
        let wrap_at = |s: &str, n: f32| wrap(s, Font::Mono, 10.0, (n + 0.1) * em);
        assert_eq!(wrap_at("ab cd", 5.0), ["ab cd"]);
        assert_eq!(wrap_at("ab cd", 4.0), ["ab", "cd"]);
        assert_eq!(wrap_at("a\n\nb", 4.0), ["a", "", "b"]);
        assert_eq!(
            wrap_at("x abcdefgh ij", 3.0),
            ["x", "abc", "def", "gh", "ij"]
        );
        assert_eq!(wrap_at("−−− −", 2.0), ["−−", "−", "−"]);
        // A line too narrow for one character still makes progress.
        assert_eq!(wrap_at("ab", 0.0), ["a", "b"]);
        assert!(wrap_at("", 4.0).is_empty());
    }

    #[test]
    fn wrapped_lines_fit_and_lose_nothing() {
        let text = format!("{SYMBOLS} {}", "WΩm".repeat(80));
        for font in Font::ALL {
            let lines = wrap(&text, font, 9.0, 100.0);
            for l in &lines {
                assert!(width(l, font, 9.0) <= 100.0 + 1e-3, "{l:?}");
            }
            let glued = |s: &str| s.replace(' ', "");
            assert_eq!(glued(&lines.concat()), glued(&text));
        }
    }
}
