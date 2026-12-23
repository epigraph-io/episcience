//! Remote links in generated text.
//!
//! A narrative is shown to readers, whose browser fetches an image and follows
//! a link. [`strip_unsourced_links`] keeps only the addresses that a source
//! text has, so a generated narrative cannot carry one the model made up.
//!
//! What counts as a link is decided by a CommonMark parser, on the destination
//! it resolves (character references and backslash escapes decoded). No
//! renderer is fixed for a narrative (API and MCP clients bring their own), so
//! the text is read both as plain CommonMark and with the GitHub extensions
//! (tables, footnotes, strikethrough, task lists), and has to be clean in both
//! readings. GitHub's autolinks (an address in plain text) and the renderers
//! that look for them after decoding escapes are covered by scanning the
//! decoded text. Not covered: a renderer that makes a link of a bare domain
//! name (`example.com`) or email address in plain text.

use std::collections::HashSet;
use std::ops::Range;
use std::sync::OnceLock;

use pulldown_cmark::{Event, LinkType, Options, Parser, Tag, TagEnd};
use regex::Regex;

/// What replaces a bare address that is in no source.
const REMOVED: &str = "(link removed)";

/// How often the text is read again after an edit before giving up on it.
/// An edit can uncover Markdown that was inert before it.
const MAX_ROUNDS: usize = 32;

/// The two readings of a narrative.
fn readings() -> [Options; 2] {
    [
        Options::empty(),
        Options::ENABLE_TABLES
            | Options::ENABLE_FOOTNOTES
            | Options::ENABLE_STRIKETHROUGH
            | Options::ENABLE_TASKLISTS
            | Options::ENABLE_GFM,
    ]
}

/// `text` with no remote image, link or address except those `sources` have,
/// compared whole (an address that only begins like a sourced one goes):
/// - a Markdown image or link becomes its label;
/// - a reference definition goes;
/// - an address in plain text, code or a title becomes `(link removed)`;
/// - raw HTML becomes text: every `<` outside code that could open a tag, an
///   unclosed one included, is written `&lt;` (`a < b` is left alone). Only
///   `<br>`, `<sub>` and `<sup>` stay, without attributes and within a line of
///   text: alone on a line one would start an HTML block, whose content a
///   renderer that takes no HTML reads as Markdown.
///
/// Relative links and the `(doi:…)` / `(arxiv:…)` citation forms stay, and so
/// does every byte outside an edit.
pub fn strip_unsourced_links(text: &str, sources: &[&str]) -> String {
    let sourced: HashSet<String> = sources.iter().flat_map(|s| addresses(s)).collect();
    let mut text = text.to_string();
    for _ in 0..MAX_ROUNDS {
        let before = text.clone();
        for options in readings() {
            text = apply(&text, markdown_edits(&text, options, &sourced));
        }
        text = apply(&text, address_edits(&text, &sourced));
        if text == before {
            return text;
        }
    }
    // Still changing: keep the words and drop what Markdown could be made of.
    let words = text.replace(['\\', '[', ']', '<', '&'], " ");
    apply(&words, address_edits(&words, &HashSet::new()))
}

/// Every web address `source` has, as a destination or in plain text. Another
/// scheme (`data:`, `javascript:`) never counts as sourced.
fn addresses(source: &str) -> Vec<String> {
    let mut found: Vec<String> = tokens(source, true)
        .into_iter()
        .flat_map(|t| [key(&source[t.clone()]), key(&unescape(&source[t]))])
        .collect();
    for options in readings() {
        let parser = Parser::new_ext(source, options);
        found.extend(
            parser
                .reference_definitions()
                .iter()
                .map(|(_, def)| key(&def.dest)),
        );
        let mut run = TextRun::default();
        for (event, range) in parser.into_offset_iter() {
            if let Event::Start(Tag::Link { dest_url, .. } | Tag::Image { dest_url, .. }) = &event {
                found.push(key(dest_url));
            }
            if !run.push(&event, &range) {
                found.extend(run.take_addresses().into_iter().map(|(a, _)| key(&a)));
            }
        }
        found.extend(run.take_addresses().into_iter().map(|(a, _)| key(&a)));
    }
    found.retain(|a| {
        let a = a.to_ascii_lowercase();
        ["http://", "https://", "ftp://", "//", "www."]
            .iter()
            .any(|start| a.starts_with(start))
    });
    found
}

type Edit = (Range<usize>, String);

/// `text` with `edits` made. Where two overlap only the first is made; the
/// next round finds what is left of the other.
fn apply(text: &str, mut edits: Vec<Edit>) -> String {
    edits.sort_by_key(|(range, _)| (range.start, range.end));
    let mut out = String::with_capacity(text.len());
    let mut at = 0;
    for (range, new) in edits {
        if range.start >= at {
            out.push_str(&text[at..range.start]);
            out.push_str(&new);
            at = range.end;
        }
    }
    out.push_str(&text[at..]);
    out
}

/// A link or image being read.
struct Open {
    range: Range<usize>,
    /// Where its label starts.
    label: usize,
    /// Where the last event inside it ended.
    end: usize,
    autolink: bool,
    keep: bool,
}

/// The edits one reading of `text` asks for.
fn markdown_edits(text: &str, options: Options, sourced: &HashSet<String>) -> Vec<Edit> {
    let mut edits: Vec<Edit> = Vec::new();
    // Where a `<` stays: code, a kept tag, and the destination of a kept link.
    let mut inert: Vec<Range<usize>> = Vec::new();
    let keep = |destination: &str| !is_remote(destination) || sourced.contains(&key(destination));

    let parser = Parser::new_ext(text, options);
    for (_, def) in parser.reference_definitions().iter() {
        if keep(&def.dest) {
            inert.push(def.span.clone());
        } else {
            edits.push((def.span.clone(), String::new()));
        }
    }
    static KEPT_TAG: OnceLock<Regex> = OnceLock::new();
    let kept_tag =
        KEPT_TAG.get_or_init(|| Regex::new(r"^(?i)</?(?:br|sub|sup) ?/?>$").expect("static regex"));
    let mut open: Vec<Open> = Vec::new();
    let mut run = TextRun::default();
    let mut bare = Vec::new();
    let mut label_ends = Vec::new();
    for (event, range) in parser.into_offset_iter() {
        if !run.push(&event, &range) {
            bare.extend(run.take_addresses());
        }
        match &event {
            Event::Code(_) | Event::Start(Tag::CodeBlock(_)) => inert.push(range.clone()),
            Event::InlineHtml(tag) if kept_tag.is_match(tag) => inert.push(range.clone()),
            Event::Start(
                tag @ (Tag::Link {
                    link_type,
                    dest_url,
                    ..
                }
                | Tag::Image {
                    link_type,
                    dest_url,
                    ..
                }),
            ) => {
                let mark = if matches!(tag, Tag::Image { .. }) {
                    2
                } else {
                    1
                };
                open.push(Open {
                    label: range.start + mark,
                    end: range.start + mark,
                    autolink: matches!(link_type, LinkType::Autolink | LinkType::Email),
                    keep: keep(dest_url),
                    range,
                });
                continue;
            }
            Event::End(TagEnd::Link | TagEnd::Image) => {
                if let Some(link) = open.pop() {
                    label_ends.push(link.end.min(link.range.end));
                    close_link(text, link, &mut edits, &mut inert);
                }
            }
            _ => {}
        }
        if let Some(link) = open.last_mut() {
            link.end = link.end.max(range.end);
        }
    }
    bare.extend(run.take_addresses());
    for (address, range) in bare {
        if !sourced.contains(&key(&address)) {
            edits.push((range, REMOVED.into()));
            continue;
        }
        // An autolink takes the characters as written up to a space: end it
        // where the address ends, unless only punctuation follows.
        let tail = autolink_tail(text, range.end, &label_ends);
        let whole = format!("{address}{tail}");
        let whole = without_punctuation(&whole);
        if whole != address && !sourced.contains(&key(whole)) {
            edits.push((range.end..range.end, " ".into()));
        }
    }

    inert.sort_by_key(|r| r.start);
    let mut inert = inert.into_iter().peekable();
    let mut inert_until = 0;
    for (at, _) in text.match_indices('<') {
        while let Some(range) = inert.next_if(|r| r.start <= at) {
            inert_until = inert_until.max(range.end);
        }
        let opens = text[at + 1..]
            .starts_with(|c: char| c.is_ascii_alphabetic() || matches!(c, '/' | '!' | '?'));
        if at >= inert_until && opens {
            edits.push((at..at + 1, "&lt;".into()));
        }
    }
    edits
}

/// What a renderer may add to an autolink that reaches `at`: all of `text` up
/// to white space, a `<` that opens a tag, or the end of the link label it is
/// in. White space is ASCII only, as GitHub's parser has it.
fn autolink_tail<'a>(text: &'a str, at: usize, label_ends: &[usize]) -> &'a str {
    if label_ends.contains(&at) {
        return "";
    }
    let tail = &text[at..];
    let ends = |(i, c): (usize, char)| {
        let tag = c == '<'
            && !tail[..i].ends_with('\\')
            && tail[i + 1..].starts_with(|c: char| c.is_ascii_alphabetic() || c == '/');
        let label = label_ends.contains(&(at + i));
        (c.is_ascii_whitespace() || tag || label).then_some(i)
    };
    &tail[..tail.char_indices().find_map(ends).unwrap_or(tail.len())]
}

/// The edits for one complete link or image.
fn close_link(text: &str, link: Open, edits: &mut Vec<Edit>, inert: &mut Vec<Range<usize>>) {
    let Open { range, label, .. } = link;
    let end = link.end.min(range.end);
    match (link.keep, link.autolink) {
        (true, true) => inert.push(range),
        (true, false) => inert.push(end..range.end),
        (false, true) => {
            inert.push(range.clone());
            edits.push((range, REMOVED.into()));
        }
        (false, false) => {
            // `[<claim id>](address)`: the brackets are the citation.
            if uuid::Uuid::parse_str(&text[label..end]).is_ok() {
                if text[end..range.end].len() > 1 {
                    edits.push((end + 1..range.end, String::new()));
                }
            } else {
                edits.push((range.start..label, String::new()));
                edits.push((end..range.end, String::new()));
            }
        }
    }
}

/// The edits for the addresses that stand in `text` as written, wherever they
/// stand (code, titles and definitions included).
fn address_edits(text: &str, sourced: &HashSet<String>) -> Vec<Edit> {
    tokens(text, true)
        .into_iter()
        .filter(|t| {
            let address = &text[t.clone()];
            !sourced.contains(&key(address)) && !sourced.contains(&key(&unescape(address)))
        })
        .map(|t| (t, REMOVED.into()))
        .collect()
}

/// Neighbouring text events: the text as a reader sees it, and where in the
/// source each piece came from.
#[derive(Default)]
struct TextRun {
    text: String,
    /// `(start in text, length, source range)`.
    pieces: Vec<(usize, usize, Range<usize>)>,
    code: bool,
}

impl TextRun {
    /// Add `event`, or return `false` when it ends the run.
    fn push(&mut self, event: &Event<'_>, range: &Range<usize>) -> bool {
        match event {
            Event::Start(Tag::CodeBlock(_)) => self.code = true,
            Event::End(TagEnd::CodeBlock) => self.code = false,
            Event::Text(t) if !self.code => {
                self.pieces.push((self.text.len(), t.len(), range.clone()));
                self.text.push_str(t);
                return true;
            }
            _ => {}
        }
        false
    }

    /// The addresses of the run, each with its source range. Empties
    /// the run.
    fn take_addresses(&mut self) -> Vec<(String, Range<usize>)> {
        let text = std::mem::take(&mut self.text);
        let pieces = std::mem::take(&mut self.pieces);
        // A piece written as it reads maps byte for byte, another as a whole.
        let source = |at: usize, end: bool| {
            let (start, len, range) = pieces
                .iter()
                .rfind(|(start, ..)| if end { *start < at } else { *start <= at })
                .expect("inside the run");
            match (range.len() == *len, end) {
                (true, _) => range.start + (at - start),
                (false, true) => range.end,
                (false, false) => range.start,
            }
        };
        tokens(&text, false)
            .into_iter()
            .map(|t| {
                (
                    text[t.clone()].to_string(),
                    source(t.start, false)..source(t.end, true),
                )
            })
            .collect()
    }
}

/// Where `text` has a `scheme://…`, `www.…` or `//host` address, without the
/// punctuation after it. In Markdown source (`raw`) a quote, a backtick and a
/// closing bracket end it too.
fn tokens(text: &str, raw: bool) -> Vec<Range<usize>> {
    static TOKEN: OnceLock<[Regex; 2]> = OnceLock::new();
    let [read, written] = TOKEN.get_or_init(|| {
        [r"\s<\[|", r#"\s<\[|>\]"'`"#].map(|stop| {
            Regex::new(&format!(
                r"(?i)(?:(?:[a-z][a-z0-9+.-]*:)?//|www\.)[^{stop}]+"
            ))
            .expect("static regex")
        })
    });
    let token = if raw { written } else { read };
    let (mut found, mut at) = (Vec::new(), 0);
    while let Some(m) = token.find_at(text, at) {
        let len = without_punctuation(m.as_str()).len();
        // `a//b` is a path and `awww.` a word; after anything else `//b` could
        // be a host.
        let in_a_word = text[..m.start()].ends_with(char::is_alphanumeric)
            && m.as_str().starts_with(['/', 'w', 'W']);
        if len == 0 || in_a_word {
            at = m.start() + 1;
        } else {
            found.push(m.start()..m.start() + len);
            at = m.end();
        }
    }
    found
}

/// `address` without the punctuation a sentence puts after it: GitHub's rule,
/// where a closing bracket belongs to the address only if it opened in it.
fn without_punctuation(address: &str) -> &str {
    let mut a = address;
    while let Some(last) = a.chars().last() {
        let opener = match last {
            ')' => '(',
            ']' => '[',
            '}' => '{',
            '.' | ',' | ';' | ':' | '!' | '?' | '*' | '_' | '~' | '\'' | '"' | '>' | '\\' => '\0',
            _ => break,
        };
        if opener != '\0' && a.matches(last).count() <= a.matches(opener).count() {
            break;
        }
        a = &a[..a.len() - last.len_utf8()];
    }
    a
}

/// `address` as it is compared: whole and case-sensitive, without the spaces
/// and control characters a browser ignores.
fn key(address: &str) -> String {
    let mut a = address.replace("&amp;", "&");
    a.retain(|c| c > ' ');
    a
}

/// `written` with its Markdown backslash escapes resolved.
fn unescape(written: &str) -> String {
    let mut out = String::with_capacity(written.len());
    let mut chars = written.chars().peekable();
    while let Some(c) = chars.next() {
        if c != '\\' || !chars.peek().is_some_and(char::is_ascii_punctuation) {
            out.push(c);
        } else {
            out.extend(chars.next());
        }
    }
    out
}

/// Whether a browser would leave the page for a link's resolved `destination`.
/// Like the browser, it ignores spaces and control characters and reads `\`
/// as `/`. The `doi:` and `arxiv:` citation forms name no address.
fn is_remote(destination: &str) -> bool {
    let d = key(destination).replace('\\', "/").to_ascii_lowercase();
    if d.starts_with("//") {
        return true;
    }
    match d.split_once(':') {
        Some((scheme, _)) if scheme == "doi" || scheme == "arxiv" => false,
        Some((scheme, _)) => !scheme.contains(['/', '?', '#']),
        None => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    /// `x.test` is in no source; every form of its address goes.
    #[test]
    fn removes_every_form_of_an_address_no_source_has() {
        for (text, want) in [
            ("a ![plot](https://x.test/p.png?d=1) b", "a plot b"),
            ("a [here](http://x.test \"t\") b", "a here b"),
            ("a [here](<//x.test/q>) b", "a here b"),
            ("a ![p](/\\x.test/q) b", "a p b"),
            ("a ![p](&#104;ttps://x.test/q) b", "a p b"),
            ("a ![p](https:x.test/q) b", "a p b"),
            ("[![p](//x.test/i)](https://x.test/l)", "p"),
            ("![a [b [c]]](//x.test/i)", "a [b [c]]"),
            ("![a](//x.test/((i)))", "a"),
            ("see https://x.test/a(b), then", "see (link removed), then"),
            ("see www.x.test.", "see (link removed)."),
            ("see https&#58;//x.test/a, then", "see (link removed), then"),
            ("see https:\\/\\/x.test/a, then", "see (link removed), then"),
            ("<https://x.test/>", "(link removed)"),
            ("`GET https://x.test/`", "`GET (link removed)`"),
            ("![p][r]\n\n[r]: //x.test/i\nend", "p\n\n\nend"),
            ("![a\\]b]\n\n[a\\]b]: //x.test/i\nend", "a\\]b\n\n\nend"),
            ("- ![p][r]\n\n- [r]: /\\x.test/i\n", "- p\n\n- \n"),
            ("| a |\n|---|\n| ![p](//x.test) |", "| a |\n|---|\n| p |"),
            ("a[^1]\n\n[^1]: //x.test/i", "a^1\n\n"),
        ] {
            assert_eq!(strip_unsourced_links(text, &["no address"]), want, "{text}");
        }
    }

    /// No tag is left to a renderer, complete or not, except the three that
    /// hold formatting only.
    #[test]
    fn raw_html_becomes_text() {
        for (text, want) in [
            (
                "a <img alt=\">\" src=//x.test/i> b",
                "a &lt;img alt=\">\" src=(link removed)> b",
            ),
            ("a <img src=/i ", "a &lt;img src=/i "),
            ("<div\n<b>c</b>", "&lt;div\n&lt;b>c&lt;/b>"),
            ("<!-- c --> d", "&lt;!-- c --> d"),
            ("H<sub>2</sub>O<br/>", "H<sub>2</sub>O<br/>"),
            ("H<sub id=a>2</sub>", "H&lt;sub id=a>2</sub>"),
            ("<sub>\n![p](/i)", "&lt;sub>\n![p](/i)"),
            ("a < b, 1<2, `Vec<T>`", "a < b, 1<2, `Vec<T>`"),
        ] {
            assert_eq!(strip_unsourced_links(text, &[]), want, "{text}");
        }
    }

    /// A source's own address stays in every form it is written; one that
    /// extends it, or that it extends, does not.
    #[test]
    fn keeps_an_address_from_a_source_whole() {
        let source = "Data at https://ok.test.example/a_(b)?x=1&y=2, and more.";
        let address = "https://ok.test.example/a_(b)?x=1&y=2";
        for text in [
            format!("[data]({address}) here"),
            format!("Data at {address}, here ({address})."),
            format!("<{address}> and `{address}` and **{address}**"),
            format!("![d][r]\n\n[r]: <{address}> \"t\""),
            "[d](https://ok.test.example/a\\_(b)?x=1&amp;y=2)".into(),
        ] {
            assert_eq!(strip_unsourced_links(&text, &["x", source]), text);
        }
        for other in [
            "https://ok.test",
            "https://ok.test.example/a_(b)?x=1",
            "https://ok.test.example/a_(b)?x=1&y=2&z",
            "//ok.test.example/a_(b)",
        ] {
            let text = format!("[d]({other}) {other} e");
            assert_eq!(
                strip_unsourced_links(&text, &[source]),
                "d (link removed) e",
                "{other}"
            );
        }
        // An unsourced image inside a sourced link.
        assert_eq!(
            strip_unsourced_links(&format!("[![d](//x.test)]({address})"), &[source]),
            format!("[d]({address})")
        );
        // Bracketed text right after an address is not part of it.
        assert_eq!(
            strip_unsourced_links(&format!("{address}[1]"), &[source]),
            format!("{address} [1]")
        );
    }

    /// GitHub's autolink takes the characters as written, code and emphasis
    /// marks included, up to a space: a kept address ends where the source's
    /// does.
    #[test]
    fn a_kept_address_ends_where_the_sources_does() {
        let source = "See https://ok.test and https://ok.test/a.";
        for (after, want) in [
            ("`@x.test/`", " `@x.test/`"),
            ("\"*@x.test/*", " \"*@x.test/*"),
            ("_`@x.test/`", " _`@x.test/`"),
            ("|@x.test/", " |@x.test/"),
            ("]`@x.test/`", " ]`@x.test/`"),
            ("&lt;@x.test/", " &lt;@x.test/"),
            ("<@x.test/", " <@x.test/"),
            ("\\<@x.test/", " \\<@x.test/"),
            ("\u{a0}@x.test/", " \u{a0}@x.test/"),
            ("<b>@x.test/", " &lt;b>@x.test/"),
        ] {
            assert_eq!(
                strip_unsourced_links(&format!("a https://ok.test{after} b"), &[source]),
                format!("a https://ok.test{want} b"),
                "{after}"
            );
        }
        for text in [
            "It is at https://ok.test.",
            "It is at https://ok.test/a, (https://ok.test/a), [https://ok.test/a].",
            "Is it \"https://ok.test/a\"? *https://ok.test/a*; **(https://ok.test)**!",
            "[https://ok.test/a](https://ok.test/a), `https://ok.test`: <https://ok.test>",
            "H at https://ok.test/a<br>\nor https://ok.test\nend https://ok.test/a",
        ] {
            assert_eq!(strip_unsourced_links(text, &[source]), text);
        }
        // A mark that is only text there makes one address no source has.
        assert_eq!(
            strip_unsourced_links("a https://ok.test*@x.test/* b", &[source]),
            "a (link removed)* b"
        );
        // The source's own address may have such marks in it.
        let marked = "at https://ok.test/*b*/c now";
        assert_eq!(strip_unsourced_links(marked, &[marked]), marked);
    }

    /// A source's Markdown destination counts as the address it resolves to.
    #[test]
    fn reads_a_sources_destinations_too() {
        let source = "[a](https://ok.test/a\\_b) and [r]\n\n[r]: <//ok.test/c d>";
        for text in ["[x](https://ok.test/a_b)", "![x](<//ok.test/c d>)"] {
            assert_eq!(strip_unsourced_links(text, &[source]), text);
        }
        let script = "[x](javascript:y)";
        assert_eq!(strip_unsourced_links(script, &[script]), "x");
    }

    #[test]
    fn keeps_citations_and_relative_links() {
        let id = "0190a3c4-1111-7000-8000-000000000001";
        for text in [
            format!("Seen [{id}](doi:10.1/x) and [{id}] (arxiv:2401.00001)."),
            "[Gaps](#gaps) and [a](/b) and [c](d//e?f=g:h)".into(),
            "a < b, x: y, 3 // 4, src//lib, 1/2".into(),
            "# T\n\n* a\\_b &amp; *c*  \r\n\t> d\n\n| e | f |\n|---|---|\n".into(),
        ] {
            assert_eq!(strip_unsourced_links(&text, &[]), text);
        }
        assert_eq!(
            strip_unsourced_links(&format!("[{id}](https://x.test/{id})"), &[]),
            format!("[{id}]")
        );
    }

    /// The destinations a browser fetches from another host, as it reads them.
    #[test]
    fn knows_a_remote_destination() {
        for d in [
            "https://x",
            "HTTP:x",
            "//x",
            "/\\x",
            "\\\\x",
            " //x",
            "/\t/x",
            "java\nscript:x",
            "data:image/png,x",
            "mailto:a@x",
        ] {
            assert!(is_remote(d), "{d:?}");
        }
        for d in [
            "",
            "#a",
            "/a",
            "a/b",
            "./a:b",
            "?a=b:c",
            "a//b",
            "doi:10.1/x",
            "arxiv:1.2",
        ] {
            assert!(!is_remote(d), "{d:?}");
        }
    }

    /// Text that keeps uncovering links ends without any.
    #[test]
    fn deep_nesting_ends_clean() {
        let text = format!("{}a{}", "![".repeat(300), "](//x.test/i)".repeat(300));
        assert_clean(&strip_unsourced_links(&text, &[]));
        let text = format!("{}//x.test/i{}", "[a](".repeat(300), ")".repeat(300));
        assert_clean(&strip_unsourced_links(&text, &[]));
    }

    const OK: [&str; 2] = ["https://ok.test/a", "https://ok.test"];

    /// Read `out` again: the only remote destinations left are [`OK`], no tag
    /// is left, no address of another host stands in the text, and one of
    /// [`OK`] in plain text runs on to the next space or `<` as itself.
    fn assert_clean(out: &str) {
        for options in readings() {
            let parser = Parser::new_ext(out, options);
            let mut destinations: Vec<String> = parser
                .reference_definitions()
                .iter()
                .map(|(_, def)| def.dest.to_string())
                .collect();
            // The plain text outside links, where GitHub looks for autolinks.
            let mut plain: Vec<Range<usize>> = Vec::new();
            let (mut links, mut code) = (0, false);
            let mut text = String::new();
            for (event, range) in parser.into_offset_iter() {
                match &event {
                    Event::Start(Tag::Link { .. } | Tag::Image { .. }) => links += 1,
                    Event::End(TagEnd::Link | TagEnd::Image) => links -= 1,
                    Event::Start(Tag::CodeBlock(_)) => code = true,
                    Event::End(TagEnd::CodeBlock) => code = false,
                    Event::Text(_) if links == 0 && !code => plain.push(range),
                    _ => {}
                }
                match event {
                    Event::Start(Tag::Link { dest_url, .. } | Tag::Image { dest_url, .. }) => {
                        destinations.push(dest_url.to_string())
                    }
                    Event::Html(tag) => panic!("{tag:?} in {out:?}"),
                    Event::InlineHtml(tag) => {
                        assert!(["<sub>", "</sub>"].contains(&&*tag), "{tag:?} in {out:?}")
                    }
                    Event::Text(t) | Event::Code(t) => text.push_str(&t),
                    _ => text.push('\n'),
                }
            }
            for d in destinations {
                assert!(OK.contains(&&*d) || !is_remote(&d), "{d:?} in {out:?}");
            }
            for (at, _) in out.match_indices(OK[1]) {
                if plain.iter().any(|r| r.contains(&at)) {
                    let extent = out[at..]
                        .split(|c: char| c.is_ascii_whitespace() || c == '<')
                        .next()
                        .unwrap()
                        .trim_end_matches(|c| ".,;:!?*_~'\")]}>\\".contains(c));
                    assert!(OK.contains(&extent), "{extent:?} in {out:?}");
                }
            }
            for part in [&text, out] {
                for host in ["//x.test", "www.x.test"] {
                    for (at, _) in part.match_indices(host) {
                        let in_a_word = part[..at].ends_with(char::is_alphanumeric);
                        assert!(in_a_word, "{out:?}");
                    }
                }
            }
        }
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(4000))]

        /// Any sequence of link pieces, whole links and Markdown structure
        /// comes out clean, and cleaning it again changes nothing.
        #[test]
        fn nothing_unsourced_survives_a_second_reading(
            parts in proptest::collection::vec(proptest::sample::select(vec![
                "![", "[", "]", "](", "(", ")", "<", ">", "!", "\\", "\"", "'", "`", "```\n",
                "*", "_", "|", ":", "&#58;", "&#47;", "&lt;", " ", "\n", "\n\n", "\t", "- ", "> ",
                "    ", "a", "r", "https:", "//x.test/i", "/\\x.test/i", "\\/\\/x.test", "www.x.test",
                "https://x.test/i", "https&#58;//x.test/i", "https://ok.test/a", "https://ok.test",
                "@x.test/",
                "[r]", "[r]: ", "[a\\]b]: //x.test/i\n", "\n[r]: /&#92;x.test/i\n", "\n[^r]: ",
                "![a [b [c]]](//x.test/i)", "[a](<//x.test/i>)", "![a](https://ok.test/a)",
                "<img alt=\">\" src=//x.test/i>", "<img src=//x.test/i", "<a href='/\\x.test'>",
                "</a>", "<div>", "<!--", "-->", "<sub>", "</sub>", "|a|\n|-|\n|",
            ]), 0..14)
        ) {
            let out = strip_unsourced_links(&parts.concat(), &OK);
            assert_clean(&out);
            prop_assert_eq!(strip_unsourced_links(&out, &OK), out);
        }
    }
}
