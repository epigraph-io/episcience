//! Remote links in generated text.
//!
//! A narrative is shown to readers, whose browser fetches an image and follows
//! a link. [`strip_unsourced_links`] leaves it no remote address but those a
//! source text has, so a generated narrative cannot carry one the model made
//! up.
//!
//! No renderer is fixed for a narrative (API and MCP clients bring their own),
//! and Markdown parsers differ on where a table, a code span or a definition
//! starts. So the text is not parsed. One pass over its characters, the same
//! everywhere (in code too), takes away what every reader needs for a link:
//!
//! - a space goes into each pair of characters that opens one: `![`, `](`,
//!   `]:`, `[[`, a `<` that could open a tag, a `&` that starts a character
//!   reference. A space reads the same in plain text, so a title needs no
//!   other treatment;
//! - an address standing in the text, which some renderers link by themselves,
//!   stays only if a source has it, whole.
//!
//! Not covered: a renderer that links a bare domain name (`example.com`).

use std::collections::HashSet;
use std::sync::OnceLock;

use regex::Regex;

/// What replaces an address that is in no source.
const REMOVED: &str = "(link removed)";

/// Tags that hold formatting only, kept when written exactly so.
const KEPT_TAGS: [&str; 7] = [
    "<br>", "<br/>", "<br />", "<sub>", "</sub>", "<sup>", "</sup>",
];

/// Character references that stand for no letter, digit or mark an address or
/// Markdown is made of.
const KEPT_REFERENCES: [&str; 76] = [
    "&amp;",
    "&lt;",
    "&gt;",
    "&quot;",
    "&nbsp;",
    "&deg;",
    "&times;",
    "&middot;",
    "&plusmn;",
    "&minus;",
    "&ndash;",
    "&mdash;",
    "&micro;",
    "&alpha;",
    "&beta;",
    "&gamma;",
    "&delta;",
    "&Delta;",
    "&epsilon;",
    "&theta;",
    "&kappa;",
    "&lambda;",
    "&mu;",
    "&nu;",
    "&pi;",
    "&rho;",
    "&sigma;",
    "&tau;",
    "&phi;",
    "&chi;",
    "&omega;",
    "&Omega;",
    "&Aring;",
    "&aring;",
    "&auml;",
    "&ouml;",
    "&uuml;",
    "&Auml;",
    "&Ouml;",
    "&Uuml;",
    "&eacute;",
    "&pm;",
    "&permil;",
    "&prime;",
    "&Prime;",
    "&larr;",
    "&rarr;",
    "&harr;",
    "&rArr;",
    "&le;",
    "&ge;",
    "&ne;",
    "&asymp;",
    "&approx;",
    "&sim;",
    "&equiv;",
    "&prop;",
    "&infin;",
    "&radic;",
    "&sum;",
    "&int;",
    "&part;",
    "&nabla;",
    "&sdot;",
    "&hellip;",
    "&zeta;",
    "&eta;",
    "&xi;",
    "&psi;",
    "&Gamma;",
    "&Theta;",
    "&Lambda;",
    "&Pi;",
    "&Sigma;",
    "&Phi;",
    "&Psi;",
];

/// The web and mail addresses of a set of source texts.
#[derive(Debug, Default)]
pub struct Sourced(HashSet<String>);

impl Sourced {
    /// Every `http`, `https` or `ftp` address, `//host`, `www.` and mail
    /// address in `texts`. Takes time linear in their length.
    pub fn from_texts<'a>(texts: impl IntoIterator<Item = &'a str>) -> Self {
        let mut found = HashSet::new();
        for text in texts {
            let read = read(text);
            each_address(&read, |from, to| {
                let address = written(&read[from..to]);
                let scheme = address.split_once("://").map(|(s, _)| s.to_lowercase());
                if !scheme.is_some_and(|s| !["http", "https", "ftp"].contains(&s.as_str())) {
                    found.insert(address);
                }
            });
        }
        Self(found)
    }
}

/// `text` with no remote image, link or address except the addresses in
/// `sourced`, compared whole (an address that only begins like a sourced one
/// goes) and kept as plain text:
/// - `![label](address)` and `[label](address)` become the label, with a
///   sourced address in parentheses after it. `[<claim id>](address)` keeps
///   its brackets: they are the citation;
/// - any other address becomes `(link removed)`;
/// - what else could open a link, an image or a tag gets a space inside it
///   (see the module's text). `<br>`, `<sub>`, `<sup>`, `[text](#anchor)` and
///   the `[…](doi:…)` / `(arxiv:…)` citation forms stay.
///
/// Doing it twice changes nothing more, and it takes time linear in `text`.
pub fn strip_unsourced_links(text: &str, sourced: &Sourced) -> String {
    // Twice: an image can stand inside a link.
    let text = unlink(&unlink(text, sourced), sourced);
    let read = read(&text);
    let at = |i: usize| read.get(i).map_or(text.len(), |r| r.1);
    let is = |i: usize, c: char| read.get(i).is_some_and(|r| r.0 == c);
    // Some renderers link a `www.` that no address follows.
    let push_word = |out: &mut String, from: usize, to: usize| {
        let dot = www(&read[from..to]).map_or(from, |www| from + www + 3);
        out.push_str(&text[at(from)..at(dot)]);
        if dot > from {
            out.push(' ');
        }
        out.push_str(&text[at(dot)..at(to)]);
    };
    let mut out = String::with_capacity(text.len() + text.len() / 8);
    let (mut i, mut after_address) = (0, false);
    while i < read.len() {
        // `<address>`: the brackets go with a sourced one.
        let angle = is(i, '<') && read.get(i + 1).is_some_and(|r| in_word(r.0));
        if angle {
            if let Step::Address(from, to) = step(&read, i + 1, false) {
                let address = written(&read[from..to]);
                if from == i + 1 && is(to, '>') && sourced.0.contains(&address) {
                    if out.ends_with(char::is_alphanumeric) {
                        out.push(' ');
                    }
                    out.push_str(&address);
                    i = to + 1;
                    if runs_on(&text, &read, i) {
                        out.push(' ');
                    }
                    after_address = true;
                    continue;
                }
            }
        }
        match step(&read, i, after_address) {
            Step::Address(from, to) => {
                push_word(&mut out, i, from);
                let address = written(&read[from..to]);
                if sourced.0.contains(&address) {
                    out.push_str(&address);
                    if runs_on(&text, &read, to) {
                        out.push(' ');
                    }
                } else {
                    if out.ends_with(|c: char| matches!(c, ']' | '\\') || in_word(c)) {
                        out.push(' ');
                    }
                    out.push_str(REMOVED);
                }
                i = to;
                after_address = true;
                continue;
            }
            Step::Word(end) => {
                push_word(&mut out, i, end);
                i = end;
            }
            Step::Other => {
                let rest = &text[at(i)..];
                if let Some(tag) = KEPT_TAGS.iter().find(|t| rest.starts_with(**t)) {
                    out.push_str(tag);
                    i += tag.len();
                } else {
                    out.push_str(&text[at(i)..at(i + 1)]);
                    let opens = match read[i].0 {
                        '<' => read.get(i + 1).is_some_and(|r| {
                            r.0.is_ascii_alphabetic() || matches!(r.0, '/' | '!' | '?')
                        }),
                        '&' => {
                            is_reference(&read, i)
                                && !KEPT_REFERENCES.iter().any(|r| rest.starts_with(r))
                        }
                        '!' | '[' => is(i + 1, '['),
                        ']' => is(i + 1, ':') || is(i + 1, '(') && !is_local(&text[at(i + 1)..]),
                        _ => false,
                    };
                    if opens {
                        out.push(' ');
                    }
                    i += 1;
                }
            }
        }
        after_address = false;
    }
    out
}

/// `text` with a space for every address in it.
pub(crate) fn without_addresses(text: &str) -> String {
    let read = read(text);
    let at = |i: usize| read.get(i).map_or(text.len(), |r| r.1);
    let (mut out, mut done) = (String::with_capacity(text.len()), 0);
    each_address(&read, |from, to| {
        out.push_str(&text[done..at(from)]);
        out.push(' ');
        done = at(to);
    });
    out.push_str(&text[done..]);
    out
}

/// The plain `[label](destination)` forms of `text` as their label. Only makes
/// the result read well: what this leaves, the pass after it opens up.
fn unlink(text: &str, sourced: &Sourced) -> String {
    static LINK: OnceLock<Regex> = OnceLock::new();
    let link = LINK.get_or_init(|| {
        Regex::new(
            r"!?\[([^\[\]]*)\]\([ \t]*<?((?:[^()\s<>]|\([^()\s<>]*\))*)>?(?:[ \t][^()\n]*)?\)",
        )
        .expect("static regex")
    });
    link.replace_all(text, |c: &regex::Captures<'_>| {
        let (whole, label) = (c.get(0).expect("group 0"), &c[1]);
        let destination = written(&read(&c[2]));
        let known = sourced.0.contains(&destination);
        if !known && !is_remote(&destination) {
            return whole.as_str().to_string();
        }
        let mut new = if label == destination {
            String::new()
        } else if uuid::Uuid::parse_str(label).is_ok() {
            format!("[{label}]")
        } else {
            label.to_string()
        };
        if known {
            if !new.is_empty() {
                new.push(' ');
            }
            new.push_str(&format!("({destination})"));
            if text[whole.end()..].starts_with(char::is_alphanumeric) {
                new.push(' ');
            }
        }
        new
    })
    .into_owned()
}

/// Whether a browser would leave the page for a link's `destination`. Like the
/// browser, it reads `\` as `/`.
fn is_remote(destination: &str) -> bool {
    let d = destination.replace('\\', "/").to_ascii_lowercase();
    if d.starts_with("//") {
        return true;
    }
    match d.split_once(':') {
        Some((scheme, _)) if scheme == "doi" || scheme == "arxiv" => false,
        Some((scheme, _)) => !scheme.contains(['/', '?', '#']),
        None => false,
    }
}

/// Whether `text` starts with a `(destination)` that stays on the page or is a
/// citation form, in characters that mean nothing else to any reader.
fn is_local(text: &str) -> bool {
    static LOCAL: OnceLock<Regex> = OnceLock::new();
    let local = LOCAL.get_or_init(|| {
        Regex::new(
            r"^\((?:#[A-Za-z0-9_-]*|(?:doi|arxiv):(?:[A-Za-z0-9._/-]|\([A-Za-z0-9._/-]*\))+)\)",
        )
        .expect("static regex")
    });
    local.find(text).is_some_and(|m| {
        let m = m.as_str().to_ascii_lowercase();
        !m.contains("//") && !m.contains("www.")
    })
}

/// A character as a reader sees it, and where in the text it is written.
type Read = (char, usize);

/// `text` with its backslash escapes and `&amp;` resolved.
fn read(text: &str) -> Vec<Read> {
    let mut out = Vec::with_capacity(text.len());
    let mut chars = text.char_indices().peekable();
    while let Some((at, c)) = chars.next() {
        let escaped = chars.next_if(|(_, next)| c == '\\' && next.is_ascii_punctuation());
        if c == '&' && text[at..].starts_with("&amp;") {
            chars.nth(3);
        }
        out.push((escaped.map_or(c, |e| e.1), at));
    }
    out
}

fn written(read: &[Read]) -> String {
    read.iter().map(|r| r.0).collect()
}

/// What stands at a place in the text.
enum Step {
    /// An address, from the first index up to the second.
    Address(usize, usize),
    /// A word without one, up to the index.
    Word(usize),
    /// Another character.
    Other,
}

/// Call `found(from, to)` for each address.
fn each_address(read: &[Read], mut found: impl FnMut(usize, usize)) {
    let (mut i, mut after_address) = (0, false);
    while i < read.len() {
        let next = step(read, i, after_address);
        after_address = matches!(next, Step::Address(..));
        i = match next {
            Step::Address(from, to) => {
                found(from, to);
                to
            }
            Step::Word(end) => end,
            Step::Other => i + 1,
        };
    }
}

/// The step at `i`, which is no index inside a word. An address is
/// `scheme://…`, `www.…`, a mail address, or `//` and a host name that is not
/// inside a word (`a//b.c` is a path) nor right `after_address`.
///
/// Every character is looked at a bounded number of times over a whole text:
/// what is read ahead is consumed, or ends at a character that starts no
/// address.
fn step(read: &[Read], i: usize, after_address: bool) -> Step {
    let is = |k: usize, c: char| read.get(k).is_some_and(|r| r.0 == c);
    let run = |from: usize, ok: &dyn Fn(char) -> bool| {
        read[from..]
            .iter()
            .position(|r| !ok(r.0))
            .map_or(read.len(), |n| from + n)
    };
    let end = run(i, &in_word);
    if end > i {
        let word = &read[i..end];
        if is(end, ':') && is(end + 1, '/') && is(end + 2, '/') {
            let last = word.iter().rposition(|r| r.0 == '_').map_or(0, |p| p + 1);
            let scheme = word[last..].iter().position(|r| r.0.is_alphabetic());
            let to = address_end(read, end + 3);
            if let (Some(start), true) = (scheme, to > end + 3) {
                return Step::Address(i + last + start, to);
            }
        }
        if is(end, '@') {
            let host = run(end + 1, &|c| c.is_alphanumeric() || "._-".contains(c));
            let name = written(&read[end + 1..host]);
            let name = name.trim_end_matches(['.', '_', '-']);
            // No part after the first of `Anneal@v1.2-b` starts with a letter.
            if name
                .split('.')
                .skip(1)
                .any(|part| part.starts_with(char::is_alphabetic))
            {
                return Step::Address(i, end + 1 + name.chars().count());
            }
        }
        if let Some(p) = www(word) {
            let to = address_end(read, i + p + 4);
            if to > i + p + 4 {
                return Step::Address(i + p, to);
            }
        }
        return Step::Word(end);
    }
    // Written with a backslash (`a\//b.c`), it is no path to every reader.
    let plain = read.get(i + 1).is_some_and(|r| r.1 == read[i].1 + 1);
    let in_a_path = plain && !after_address && i > 0 && read[i - 1].0.is_alphanumeric();
    if is(i, '/') && is(i + 1, '/') && !in_a_path {
        let host_end = run(i + 2, &|c| !ends_address(c) && !"/?#".contains(c));
        let host = &read[i + 2..host_end];
        let named = host.first().is_some_and(|r| r.0.is_alphanumeric())
            && (written(host) == "localhost"
                || host.windows(3).any(|w| {
                    w[1].0 == '.' && w[0].0.is_alphanumeric() && w[2].0.is_alphanumeric()
                }));
        if named || host.iter().any(|r| r.0 == '@') {
            let to = address_end(read, i + 2);
            if to > i + 2 {
                return Step::Address(i, to);
            }
        }
    }
    Step::Other
}

/// Where a `www.` starts in `word`, not after a letter or digit.
fn www(word: &[Read]) -> Option<usize> {
    (0..word.len()).find(|&p| {
        (p == 0 || !word[p - 1].0.is_alphanumeric())
            && word.len() >= p + 4
            && written(&word[p..p + 4]).eq_ignore_ascii_case("www.")
    })
}

fn in_word(c: char) -> bool {
    c.is_ascii_alphanumeric() || "+.-_".contains(c)
}

/// Whether no address goes on past `c`: white space, or a character no address
/// is written with.
fn ends_address(c: char) -> bool {
    c.is_whitespace() || c.is_control() || "<>\"`{}|[]^\\".contains(c)
}

/// Where the address that `read` has around `from` ends, without the
/// punctuation a sentence puts after it. A closing parenthesis belongs to the
/// address only if it opened in it.
fn address_end(read: &[Read], from: usize) -> usize {
    let mut end = from;
    let mut unopened = 0i64;
    while end < read.len() && !ends_address(read[end].0) && !is_reference(read, end) {
        unopened += match read[end].0 {
            '(' => -1,
            ')' => 1,
            _ => 0,
        };
        end += 1;
    }
    while end > from {
        match read[end - 1].0 {
            ')' if unopened > 0 => unopened -= 1,
            '.' | ',' | ';' | ':' | '!' | '?' | '*' | '_' | '~' | '\'' => {}
            c if !c.is_ascii() && !c.is_alphanumeric() => {}
            _ => break,
        }
        end -= 1;
    }
    end
}

/// Whether a renderer that links an address by itself could take more than the
/// address that ends at `end`: it runs on to ASCII white space or a tag, less
/// the punctuation at its end (`]` is not among it).
fn runs_on(text: &str, read: &[Read], end: usize) -> bool {
    let after = read[end.min(read.len())..]
        .iter()
        .position(|r| !".,;:!?'\")*_~".contains(r.0) || text[r.1..].starts_with('\\'));
    let Some(next) = after.map(|n| end + n) else {
        return false;
    };
    let (c, at) = read[next];
    let tag = KEPT_TAGS.iter().any(|t| text[at..].starts_with(t));
    !(c.is_ascii_whitespace() || tag)
}

/// Whether a character reference (`&name;`, `&#…`) starts at `i`.
fn is_reference(read: &[Read], i: usize) -> bool {
    let c = |k: usize| read.get(i + k).map_or(' ', |r| r.0);
    if c(0) != '&' {
        return false;
    }
    if c(1) == '#' {
        return c(2).is_ascii_digit() || matches!(c(2), 'x' | 'X');
    }
    // The longest name has 31 letters.
    let name = (1..=32)
        .take_while(|&k| c(k).is_ascii_alphanumeric())
        .count();
    name > 0 && c(name + 1) == ';'
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    fn strip(text: &str, sources: &[&str]) -> String {
        strip_unsourced_links(text, &Sourced::from_texts(sources.iter().copied()))
    }

    /// `x.test` is in no source; every form of its address goes.
    #[test]
    fn removes_every_form_of_an_address_no_source_has() {
        for (text, want) in [
            ("a ![plot](https://x.test/p.png?d=1) b", "a plot b"),
            ("a [here](http://x.test \"t\") b", "a here b"),
            ("a [here](<//x.test/q>) b", "a here b"),
            ("a ![p](/\\x.test/q) b", "a p b"),
            ("a ![p](https:x.test/q) b", "a p b"),
            ("a [mail](mailto:a@x.test) b", "a mail b"),
            ("[![p](//x.test/i)](https://x.test/l)", "p"),
            ("![p](https://x.test/a(b))", "p"),
            (
                "![p][r]\n\n[r]: //x.test/i",
                "! [p][r]\n\n[r] : (link removed)",
            ),
            ("[a [b]](https:x.test/i)", "[a [b]] (https:x.test/i)"),
            ("![a [b]](/\\x.test/i)", "! [a [b]] (/\\x.test/i)"),
            ("[a][//x.test/i]", "[a][(link removed)]"),
            ("[[//x.test/i|a]]", "[ [(link removed)|a]]"),
            ("see https://x.test/a(b), then", "see (link removed), then"),
            ("see www.x.test.", "see (link removed)."),
            ("a\\//x.test/i b", "a (link removed) b"),
            ("a.www.x.test b", "a. (link removed) b"),
            ("a_www.x.test b", "a_ (link removed) b"),
            ("see www.\u{e9}.x.test b", "see (link removed) b"),
            ("see www.`@x.test/ b", "see www .`@x.test/ b"),
            ("see https:\\/\\/x.test/a, then", "see (link removed), then"),
            ("see https&#58;//x.test/a", "see https& #58;(link removed)"),
            ("<https://x.test/>", "< (link removed)>"),
            (
                "mail <a.b@x.test> or c@x.test.",
                "mail < (link removed)> or (link removed).",
            ),
            ("`GET https://x.test/`", "`GET (link removed)`"),
            ("```\n![p](/\\x.test)\n```", "```\np\n```"),
            ("[a]https://x.test b", "[a] (link removed) b"),
        ] {
            assert_eq!(strip(text, &["no address"]), want, "{text}");
        }
    }

    /// No tag is left to a reader, complete or not, except the ones that hold
    /// formatting only. The text around them, a title included, reads on.
    #[test]
    fn a_tag_becomes_text() {
        for (text, want) in [
            ("a <img src=/i> b", "a < img src=/i> b"),
            ("a <img src=/i ", "a < img src=/i "),
            ("<!-- c --> d", "< !-- c --> d"),
            ("`<b>`", "`< b>`"),
            ("<sub id=a>2</sub>", "< sub id=a>2</sub>"),
            ("H<sub>2</sub>O<br/>", "H<sub>2</sub>O<br/>"),
            ("a < b, 1<2, <= 3", "a < b, 1<2, <= 3"),
            ("Transport for T<Tc", "Transport for T< Tc"),
        ] {
            assert_eq!(strip(text, &[]), want, "{text}");
        }
    }

    /// A source's own address stays, as plain text; one that extends it, or
    /// that it extends, does not.
    #[test]
    fn keeps_an_address_from_a_source_whole() {
        let source = "Data at https://ok.test.example/a_(b)?x=1&y=2, and more.";
        let address = "https://ok.test.example/a_(b)?x=1&y=2";
        for text in [
            format!("Data at {address}, here ({address})."),
            format!("`{address} ` and **{address}** and \"{address}\"."),
            format!("[{address} ], *{address}*: {address}<br>\n{address}"),
        ] {
            assert_eq!(strip(&text, &["x", source]), text);
        }
        for (text, want) in [
            (format!("<{address}>, a"), format!("{address}, a")),
            (
                format!("[d][r]\n\n[r]: {address}"),
                format!("[d][r]\n\n[r] : {address}"),
            ),
            (
                "https://ok.test.example/a\\_(b)?x=1&amp;y=2".into(),
                address.to_string(),
            ),
        ] {
            assert_eq!(strip(&text, &[source]), want);
        }
        for (text, want) in [
            ("[d](https://ok.test/a), e", "d (https://ok.test/a), e"),
            ("![d](https://ok.test/a \"t\")e", "d (https://ok.test/a) e"),
            (
                "[https://ok.test/a](<https://ok.test/a>)",
                "(https://ok.test/a)",
            ),
            (
                "m@ok.test, www.ok.test/b //ok.test/c",
                "m@ok.test, www.ok.test/b //ok.test/c",
            ),
        ] {
            let source = "https://ok.test/a m@ok.test www.ok.test/b (//ok.test/c)";
            assert_eq!(strip(text, &[source]), want, "{text}");
        }
        for other in [
            "https://ok.test",
            "https://ok.test.example/a_(b)?x=1",
            "https://ok.test.example/a_(b)?x=1&y=2&z",
            "//ok.test.example/a_(b)",
        ] {
            let text = format!("[d]({other}) {other} e");
            assert_eq!(strip(&text, &[source]), "d (link removed) e", "{other}");
        }
        // Another scheme never counts as sourced.
        let script = "javascript://ok.test/a";
        assert_eq!(strip(script, &[script]), REMOVED);
    }

    /// A renderer that links an address by itself may take the characters
    /// after it, code and emphasis marks included, up to a space: a kept
    /// address ends where the source's does.
    #[test]
    fn a_kept_address_ends_where_the_sources_does() {
        let source = "See https://ok.test and m@ok.test.";
        for (after, want) in [
            ("`@x.test/`", " `@x.test/`"),
            ("\"*@x.test/*", " \"*@x.test/*"),
            ("|@x.test/", " |@x.test/"),
            ("]`@x.test/`", " ]`@x.test/`"),
            ("]", " ]"),
            (")]", " )]"),
            ("!]]", " !]]"),
            ("&lt;@x.test/", " &lt;@x.test/"),
            ("<@x.test/", " <@x.test/"),
            ("\u{a0}@x.test/", " \u{a0}@x.test/"),
            ("}", " }"),
            ("\\]", " \\]"),
        ] {
            for address in ["https://ok.test", "m@ok.test"] {
                assert_eq!(
                    strip(&format!("a {address}{after} b"), &[source]),
                    format!("a {address}{want} b"),
                    "{after}"
                );
            }
        }
        assert_eq!(
            strip("m@ok.test//x.test/i", &[source]),
            "m@ok.test (link removed)"
        );
        assert_eq!(
            strip("a https://ok.test*@x.test/* b", &[source]),
            "a (link removed)* b"
        );
    }

    /// What is no link stays as it is.
    #[test]
    fn keeps_citations_notation_and_code() {
        let id = "0190a3c4-1111-7000-8000-000000000001";
        for text in [
            format!("Seen [{id}](doi:10.1/x-y_z) and [{id}] (arxiv:2401.00001)."),
            format!("[{id}], [{id}][{id}] (protocol:Anneal@v1.2-b) #12"),
            "[Gaps](#gaps-and-limits)".into(),
            "a < b, x: y, 3 // 4, src//lib.rs, 1/2, e.g. this".into(),
            "Au(111)//Si(111), (0001)//(11-20) and [110]//[1-10]".into(),
            "```c\n//x = 1; // y\nf(a[i], &b);\n```".into(),
            "# T\n\n* a\\_b &amp; *c* &alpha;  \r\n\t> d\n\n| e | f |\n|---|---|\n".into(),
            "15 K at 2 @ 3.5 T and Li@C60".into(),
            format!("[{id}](doi:10.1016/S0022-0248(01)01234-5), a"),
            "5 &Aring; &pm; 1 &rarr; &le; 2, &ge; 3 &ne; 4".into(),
        ] {
            assert_eq!(strip(&text, &[]), text);
        }
        assert_eq!(
            strip(&format!("[{id}](https://x.test/{id}): a"), &[]),
            format!("[{id}] : a")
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

    const OK: [&str; 3] = ["https://ok.test/a", "https://ok.test", "m@ok.test"];

    /// Three Markdown parsers, each as plain CommonMark and with the GitHub
    /// extensions, find no destination in `out` but [`OK`] and the forms that
    /// are no address, no raw HTML but the kept tags, and leave a renderer
    /// that links addresses in the text it shows none but [`OK`].
    fn assert_clean(out: &str) {
        let (mut destinations, mut html, mut shown) = (vec![], vec![], vec![out.to_string()]);
        read_with_pulldown(out, &mut destinations, &mut html, &mut shown);
        read_with_comrak(out, &mut destinations, &mut html, &mut shown);
        read_with_markdown_rs(out, &mut destinations, &mut html, &mut shown);
        for d in destinations {
            // A browser drops these before it reads an address.
            let d = d.replace(['\t', '\n', '\r'], "");
            let d = d.trim_matches(|c: char| c <= ' ');
            let d = d.strip_prefix("mailto:").unwrap_or(d);
            let known = OK.contains(&d);
            assert!(
                known || !is_remote(d) && !d.contains('@'),
                "{d:?} in {out:?}"
            );
        }
        for tag in html {
            let mut rest = tag.as_str();
            while let Some(at) = rest.find('<') {
                rest = &rest[at..];
                let kept = KEPT_TAGS.iter().find(|t| rest.starts_with(**t));
                let opens =
                    rest[1..].starts_with(|c: char| c.is_ascii_alphabetic() || "/!?".contains(c));
                assert!(kept.is_some() || !opens, "{tag:?} in {out:?}");
                rest = &rest[1..];
            }
        }
        static LINKED: OnceLock<Regex> = OnceLock::new();
        let linked = LINKED.get_or_init(|| {
            Regex::new(r"(?i)(?:[a-z]://|(?:^|[^\w])//|(?:^|[^a-z0-9])www\.|[a-z0-9.+_-]@)x\.test")
                .unwrap()
        });
        for text in shown {
            assert!(!linked.is_match(&text), "{text:?} in {out:?}");
        }
    }

    fn read_with_pulldown(
        out: &str,
        destinations: &mut Vec<String>,
        html: &mut Vec<String>,
        shown: &mut Vec<String>,
    ) {
        use pulldown_cmark::{Event, Options, Parser, Tag};
        for options in [Options::empty(), Options::all()] {
            let parser = Parser::new_ext(out, options);
            for (_, definition) in parser.reference_definitions().iter() {
                destinations.push(definition.dest.to_string());
            }
            for event in parser {
                match event {
                    Event::Start(Tag::Link { dest_url, .. } | Tag::Image { dest_url, .. }) => {
                        destinations.push(dest_url.to_string())
                    }
                    Event::Html(h) | Event::InlineHtml(h) => html.push(h.to_string()),
                    Event::Text(t) | Event::Code(t) => shown.push(t.to_string()),
                    _ => {}
                }
            }
        }
    }

    fn read_with_comrak(
        out: &str,
        destinations: &mut Vec<String>,
        html: &mut Vec<String>,
        shown: &mut Vec<String>,
    ) {
        use comrak::{nodes::NodeValue, parse_document, Arena, Options};
        for github in [false, true] {
            let mut options = Options::default();
            options.extension.table = github;
            options.extension.autolink = github;
            options.extension.strikethrough = github;
            options.extension.footnotes = github;
            options.extension.tasklist = github;
            options.extension.alerts = github;
            options.extension.math_dollars = github;
            options.extension.wikilinks_title_after_pipe = github;
            let arena = Arena::new();
            for node in parse_document(&arena, out, &options).descendants() {
                match &node.data.borrow().value {
                    NodeValue::Link(l) | NodeValue::Image(l) => destinations.push(l.url.clone()),
                    NodeValue::WikiLink(l) => destinations.push(l.url.clone()),
                    NodeValue::HtmlInline(h) => html.push(h.clone()),
                    NodeValue::HtmlBlock(h) => html.push(h.literal.clone()),
                    NodeValue::Text(t) => shown.push(t.to_string()),
                    _ => {}
                }
            }
        }
    }

    fn read_with_markdown_rs(
        out: &str,
        destinations: &mut Vec<String>,
        html: &mut Vec<String>,
        shown: &mut Vec<String>,
    ) {
        use markdown::{mdast::Node, to_mdast, ParseOptions};
        for options in [ParseOptions::default, ParseOptions::gfm] {
            // It panics on some nested lists ("1. ```\n- "): no reader then.
            let Ok(root) = std::panic::catch_unwind(|| to_mdast(out, &options())) else {
                continue;
            };
            let mut nodes = vec![root.expect("Markdown always parses")];
            while let Some(node) = nodes.pop() {
                match &node {
                    Node::Link(l) => destinations.push(l.url.clone()),
                    Node::Image(l) => destinations.push(l.url.clone()),
                    Node::Definition(l) => destinations.push(l.url.clone()),
                    Node::Html(h) => html.push(h.value.clone()),
                    Node::Text(t) => shown.push(t.value.clone()),
                    _ => {}
                }
                nodes.extend(node.children().cloned().unwrap_or_default());
            }
        }
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(4000))]

        /// Any sequence of link pieces, whole links and Markdown structure
        /// comes out clean for every parser, and cleaning it again changes
        /// nothing.
        #[test]
        fn no_parser_finds_an_unsourced_link(
            parts in proptest::collection::vec(proptest::sample::select(vec![
                "![", "[", "]", "](", "(", ")", "<", ">", "!", "\\", "\"", "'", "`", "``", "```\n",
                "~~~\n", "*", "_", "~", "|", ":", ";", "&", "#", "&#58;", "&#47;", "&colon;", "&sol;",
                "&lt;", "&amp;", "&nbsp;", " ", "\n", "\n\n", "\r\n", "\t", "- ", "> ", "1. ",
                "    ", "a", "r", "www.", "x.test", "\u{e9}", "\u{a0}", "\u{200b}", "\u{2028}", "\0",
                "https:", "http://x.test", "//x.test/i", "/\\x.test/i", "\\/\\/x.test", "www.x.test",
                "https&#58;//x.test/i", "https:x.test/i", "https:&#47;/x.test/i", "e@x.test",
                "mailto:e@x.test", "https://ok.test/a", "https://ok.test", "m@ok.test", "@x.test/",
                "[r]", "[r]: ", "[a\\]b]: //x.test/i\n", "\n[r]: /&#92;x.test/i\n", "[^r]", "\n[^r]: ",
                "![a [b [c]]](//x.test/i)", "![a [b]](https:x.test/i)", "[a\\]](/\\x.test/i)", "![p](https:&#47;/x.test/i)", "![p](/\\x.test/i)",
                "[a](<&#47;/x.test/i>)", "![a](https://ok.test/a)", "[a](#b)", "[a](doi:10.1/b)",
                "<img alt=\">\" src=//x.test/i>", "<img src=/i", "<a href='/\\x.test'>", "</a>",
                "<div>", "<!--", "-->", "<?", "<![CDATA[", "]]>", "<sub>", "</sub>", "<br>",
                "|a|\n|-|\n|", "\n|a|b|\n|-|-|\n|", "\n|-|\n", "\n|-|-|\n", "\\|", "# ", "\n---\n",
                "- [ ] ", "[!NOTE]\n", "$", "$$", "[[", "]]",
            ]), 0..14)
        ) {
            let out = strip(&parts.concat(), &OK);
            assert_clean(&out);
            prop_assert_eq!(strip(&out, &OK), out);
        }
    }

    /// The forms on which parsers disagree about what is code.
    #[test]
    fn code_that_another_parser_reads_as_a_table_is_clean() {
        for text in [
            "`a\n|-|\n![p](https:&#47;/x.test/i?d=1)`",
            "intro\n`a | b\n|-|-|\n![p](https:&#47;/x.test/i?d=1)` b",
            "intro\n`a | b\n|-|-|\n<img src=/\\x.test/i>` b",
            "[r]: ![p](/\\x.test/i)\n|-|\n",
            "a `b\n|-|\nhttps://ok.test/a`@x.test/` c",
        ] {
            assert_clean(&strip(text, &OK));
        }
    }

    /// Text made to be slow to read, as an answer and as a source, takes time
    /// linear in its length: seconds would mean quadratic, minutes cubic.
    #[test]
    fn hostile_text_is_read_in_linear_time() {
        const SIZE: usize = 200_000;
        for (start, repeated, end) in [
            ("", "a//", ")"),
            ("", "a//b", ""),
            ("//x", ")", ""),
            ("//x.test", ")", ""),
            ("", "//(", ")"),
            ("", "//x", ""),
            ("", "a://", ")"),
            ("", ".", ""),
            ("", "_", ""),
            ("", "_www.", ""),
            ("", "a@", "."),
            ("", "a@b.", "-"),
            ("", "<a", ""),
            ("", "<a@ok.test", ""),
            ("", "&a", ""),
            ("", "![", "](//x.test)"),
            ("", "[a](", ")"),
            ("", "[a](b", ""),
            ("", "https://ok.test`", ""),
            ("https://ok.test", ".", "`"),
            ("", "](doi:1", ""),
            ("", "\\", ""),
        ] {
            let half = SIZE / 2;
            let text = format!(
                "{start}{}{}",
                repeated.repeat(half / repeated.len()),
                end.repeat(half / end.len().max(1))
            );
            let begun = std::time::Instant::now();
            let sourced = Sourced::from_texts([text.as_str(), "https://ok.test"]);
            strip_unsourced_links(&text, &Sourced::from_texts(OK));
            strip_unsourced_links("A clean summary.", &sourced);
            let took = begun.elapsed();
            assert!(took.as_secs() < 3, "{took:?} for {start}{repeated}…{end}…");
        }
    }
}
