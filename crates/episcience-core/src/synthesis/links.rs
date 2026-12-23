//! Remote links in generated text.
//!
//! A narrative is shown to readers, whose browser fetches an image and follows
//! a link. [`strip_unsourced_links`] keeps only the addresses that stand in the
//! source text word for word, so a generated narrative cannot carry one the
//! model made up.

use std::sync::OnceLock;

use regex::{Captures, Regex};

/// What replaces a bare address that is in no source.
const REMOVED: &str = "(link removed)";

/// `text` without the remote images and links whose address is not in one of
/// `sources` word for word:
/// - a Markdown image or link becomes its label;
/// - a reference definition and an HTML tag that names an address go;
/// - a bare address becomes `(link removed)`.
///
/// Relative links and the `(doi:…)` / `(arxiv:…)` citation forms stay.
pub fn strip_unsourced_links(text: &str, sources: &[&str]) -> String {
    static TAG: OnceLock<Regex> = OnceLock::new();
    static DEFINITION: OnceLock<Regex> = OnceLock::new();
    static BARE: OnceLock<Regex> = OnceLock::new();
    let tag = TAG.get_or_init(|| {
        Regex::new(
            r#"(?i)<[a-z][^>]*[\s/"'](?:src|srcset|href|xlink:href|data|poster|background|action|style)\s*=[^>]*>"#,
        )
        .expect("static regex")
    });
    let definition = DEFINITION.get_or_init(|| {
        Regex::new(r"(?m)^[ \t>]*\[[^\]\n]+\]:[ \t]*\n?[ \t]*(\S+).*$").expect("static regex")
    });
    let bare = BARE.get_or_init(|| {
        Regex::new(r#"(?i)(?:[a-z][a-z0-9+.-]*://|\bwww\.)[^\s<>"'`\[\]]*"#).expect("static regex")
    });
    let sourced = |s: &str| sources.iter().any(|src| src.contains(s));

    let text = tag.replace_all(text, |c: &Captures| {
        if sourced(&c[0]) {
            c[0].to_string()
        } else {
            String::new()
        }
    });
    let text = strip_inline(&text, &sourced);
    let text = definition.replace_all(&text, |c: &Captures| {
        if is_remote(&c[1]) && !sourced(address(&c[1])) {
            String::new()
        } else {
            c[0].to_string()
        }
    });
    bare.replace_all(&text, |c: &Captures| {
        let url = c[0].trim_end_matches(['.', ',', ';', ':', '!', '?', ')', '*', '_']);
        if sourced(url) {
            c[0].to_string()
        } else {
            format!("{REMOVED}{}", &c[0][url.len()..])
        }
    })
    .into_owned()
}

/// Replace every unsourced inline `[label](address)` / `![label](address)` by
/// its label, inside labels too (an image as a link's label).
fn strip_inline(text: &str, sourced: &impl Fn(&str) -> bool) -> String {
    static INLINE: OnceLock<Regex> = OnceLock::new();
    let inline = INLINE.get_or_init(|| {
        Regex::new(r"(!?)\[((?:[^\[\]]|\[[^\[\]]*\])*)\]\(((?:[^()]|\([^()]*\))*)\)")
            .expect("static regex")
    });
    inline
        .replace_all(text, |c: &Captures| {
            let label = strip_inline(&c[2], sourced);
            if !is_remote(&c[3]) || sourced(address(&c[3])) {
                format!("{}[{label}]({})", &c[1], &c[3])
            } else if uuid::Uuid::parse_str(&label).is_ok() {
                // `[<claim id>](address)`: the brackets are the citation.
                format!("[{label}]")
            } else {
                label
            }
        })
        .into_owned()
}

/// The address of a link destination, without `<…>` and a title.
fn address(destination: &str) -> &str {
    destination
        .trim_start()
        .trim_start_matches('<')
        .split(|c: char| c.is_whitespace() || c == '>')
        .next()
        .unwrap_or("")
}

/// Whether a browser would leave the page for `destination`: a fetchable
/// scheme, a protocol-relative address, or one written with character
/// references or backslashes, which could hide either.
fn is_remote(destination: &str) -> bool {
    let a = address(destination).to_ascii_lowercase();
    a.contains("://")
        || a.contains("&#")
        || a.contains("&colon;")
        || a.contains("&sol;")
        || a.contains('\\')
        || a.starts_with("//")
        || ["http:", "https:", "ftp:", "data:", "javascript:", "file:"]
            .iter()
            .any(|scheme| a.starts_with(scheme))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn removes_every_form_of_an_address_no_source_has() {
        for (text, want) in [
            ("a ![plot](https://x.test/p.png?d=1) b", "a plot b"),
            ("a [here](http://x.test \"t\") b", "a here b"),
            ("a [here](<//x.test/q>) b", "a here b"),
            ("a ![p](/\\x.test/q) b", "a p b"),
            ("a ![p](&#104;ttps://x.test/q) b", "a p b"),
            ("[![p](//x.test/i)](https://x.test/l)", "p"),
            ("see https://x.test/a?b=c, then", "see (link removed), then"),
            ("see www.x.test.", "see (link removed)."),
            ("<https://x.test/>", "<(link removed)>"),
            ("a <img src=//x.test/i> b", "a  b"),
            ("a <A HREF='https://x.test'>c</A>", "a c</A>"),
            ("![p][r]\n\n[r]: //x.test/i\nend", "![p][r]\n\n\nend"),
        ] {
            assert_eq!(strip_unsourced_links(text, &["no address"]), want, "{text}");
        }
    }

    /// A source's own address stays; one that only extends it does not.
    #[test]
    fn keeps_an_address_from_a_source_word_for_word() {
        let source = "Data at https://ok.test/a_(b) and more.";
        for text in [
            "[data](https://ok.test/a_(b)) here",
            "Data at https://ok.test/a_(b), here.",
        ] {
            assert_eq!(strip_unsourced_links(text, &["x", source]), text);
        }
        assert_eq!(
            strip_unsourced_links("![d](https://ok.test/a_(b)?q=text)", &[source]),
            "d"
        );
        // An unsourced image inside a sourced link.
        assert_eq!(
            strip_unsourced_links("[![d](//x.test)](https://ok.test/a_(b))", &[source]),
            "[d](https://ok.test/a_(b))"
        );
    }

    #[test]
    fn keeps_citations_and_relative_links() {
        let id = "0190a3c4-1111-7000-8000-000000000001";
        for text in [
            format!("Seen [{id}](doi:10.1/x) and [{id}] (arxiv:2401.00001)."),
            "[Gaps](#gaps) and [a](/b)".into(),
            "a < b, x: y, 3 // 4".into(),
        ] {
            assert_eq!(strip_unsourced_links(&text, &[]), text);
        }
        assert_eq!(
            strip_unsourced_links(&format!("[{id}](https://x.test/{id})"), &[]),
            format!("[{id}]")
        );
    }
}
