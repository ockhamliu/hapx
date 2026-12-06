//! The **pure inline-link parser**: the JSDoc inline tags a documentation
//! comment may carry, read off the comment's own bytes.
//!
//! # Why a parser and not a string scan
//!
//! `{@link ./@ohos.uri:uri}` is the one HarmonyOS documentation spelling that
//! looks like a URI and is not one: `./@ohos.uri` is a *declaration module*
//! specifier and `uri` is the name declared in it, while `https://…` is a URL
//! and `javascript:…` is neither. Telling them apart is a syntax question with
//! exactly one answer, so it is answered here — once — and every consumer
//! ([`crate::features`]) reads the same tag, target, module, symbol and label
//! with the same original byte spans.
//!
//! Nothing in this module reads a snapshot, a module graph or the provider: it
//! takes text plus the byte range of one `/** … */` block and returns values.
//! Resolution — the part that needs the project — is
//! [`super::resolve`]'s.
//!
//! # What is a link, and what is not
//!
//! A `DocLink` is produced **only** for a well-formed tag: the `{@` introducer,
//! one of the three tag names ([`InlineTagKind`]) followed by whitespace, a
//! non-empty target, and a closing `}` with no `{` between the target and it.
//! Everything else is left alone rather than guessed at:
//!
//! * `{@linkx …}` is not a tag this model knows;
//! * `{@link …` with no closing brace is unterminated, and consuming the rest of
//!   the comment for it would manufacture a span no author wrote;
//! * `{@link}` and `{@link }` carry no target;
//! * an interior `{` means the text is not one tag at all.
//!
//! A malformed tag is therefore **absent** from the model, which is what lets a
//! consumer treat "tag" as "there is something here to highlight or navigate" —
//! a broken tag produces no token and no navigation target, never a fabricated
//! one.
//!
//! # Targets
//!
//! [`DocLinkTarget`] is the *shape* a target has before resolution:
//!
//! * `http:`/`https:` with `//` is a [`Url`](DocLinkTarget::Url);
//! * any other scheme spelled with `//`, and the scheme-only references listed
//!   in [`NON_SYMBOL_SCHEMES`] (`javascript:`, `mailto:`, `command:`, …), are a
//!   [`Scheme`](DocLinkTarget::Scheme) — the model refuses to read them as
//!   symbol targets, which is what keeps a documentation renderer from turning
//!   one into a link;
//! * a colon that survives those two tests is the documentation's
//!   `module:symbol` separator, so `./@ohos.uri:uri` is module
//!   `./@ohos.uri` plus symbol `uri` — **not** a scheme;
//! * a target with no colon is a [`Local`](DocLinkTarget::Local) name.
//!
//! The optional display text is what follows the target, separated by `|` or by
//! whitespace (JSDoc's two spellings); both the label's text and its span are
//! returned.

use crate::text::TextRange;

/// Hard bound on the inline-link tags one file contributes to the index.
///
/// A comment block is arbitrary user text, so the number of tags in one file is
/// an input, not a constant: the bound keeps a pathological or generated file
/// from driving unbounded resolution work. Hitting it marks the file's index
/// incomplete ([`super::DocLinkIndex::complete`]) rather than silently cutting
/// it.
pub const MAX_DOC_LINKS_PER_FILE: usize = 512;

/// The three JSDoc inline tags that carry a reference.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum InlineTagKind {
    /// `{@link …}` — the default inline tag.
    Link,
    /// `{@linkcode …}` — the display text is code.
    LinkCode,
    /// `{@linkplain …}` — the display text is plain, not code.
    LinkPlain,
}

impl InlineTagKind {
    /// The tag [`name`](Self::name) a comment wrote, or `None` for any other
    /// `{@…}` introducer.
    pub(super) fn from_name(name: &str) -> Option<InlineTagKind> {
        // JSDoc tag names are matched case-insensitively by the tooling that
        // consumes them, and a `.d.ts` comment is user text; the spelling is
        // normalized rather than refused.
        if name.eq_ignore_ascii_case("link") {
            Some(InlineTagKind::Link)
        } else if name.eq_ignore_ascii_case("linkcode") {
            Some(InlineTagKind::LinkCode)
        } else if name.eq_ignore_ascii_case("linkplain") {
            Some(InlineTagKind::LinkPlain)
        } else {
            None
        }
    }

    /// The tag's spelling without the leading `@`.
    pub const fn name(self) -> &'static str {
        match self {
            InlineTagKind::Link => "link",
            InlineTagKind::LinkCode => "linkcode",
            InlineTagKind::LinkPlain => "linkplain",
        }
    }
}

/// What an inline tag's target names, read from the target's own text.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DocLinkTarget {
    /// `<module>:<symbol>` — the target names a symbol in an explicit
    /// declaration module (`./@ohos.uri:uri`).
    ModuleSymbol {
        /// The module specifier, exactly as the comment wrote it.
        module: String,
        /// The (possibly dotted / `#`-qualified) symbol in that module.
        symbol: String,
    },
    /// A bare name, resolved where the comment lives (`Hilog.info`).
    Local {
        /// The name, exactly as the comment wrote it.
        name: String,
    },
    /// An `http`/`https` URL: a link, but never a symbol target.
    Url {
        /// The URL, exactly as the comment wrote it.
        url: String,
    },
    /// A scheme-qualified reference the model deliberately does not resolve as
    /// a symbol (`javascript:`, `mailto:`, `command:`, a non-http `//` scheme).
    Scheme {
        /// The scheme, without the `:`.
        scheme: String,
    },
}

/// One well-formed inline link tag, with every span the original comment wrote.
///
/// All spans are **byte ranges into the file text the parser was given**, in
/// source order, and they are the author's own bytes: a consumer never has to
/// re-derive a coordinate from a cleaned or deduplicated string (which is why
/// the strings here are reported alongside their spans rather than instead of
/// them).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DocLink {
    /// Which of the three tags this is.
    pub kind: InlineTagKind,
    /// The whole tag, `{` through `}`.
    pub range: TextRange,
    /// The tag name token (`link`, `linkcode`, `linkplain`), without the `@`.
    pub tag_range: TextRange,
    /// The target's text, including the module part of a `module:symbol` target
    /// and excluding the optional label.
    pub target_range: TextRange,
    /// The module part of a `module:symbol` target; `None` for a local name, a
    /// URL and a scheme.
    pub module_range: Option<TextRange>,
    /// The span a consumer anchors a symbol on: the whole target for a local
    /// name, the symbol part for `module:symbol`, and `None` for a URL and a
    /// scheme (which name no declaration).
    pub symbol_range: Option<TextRange>,
    /// The member token after `#`/`~` in a local or module-symbol target,
    /// without its signature (`CommonMethod#width(value: Length)` →
    /// `width`). The span is in this comment's file; resolution still proves
    /// the member's declaration identity.
    pub member_range: Option<TextRange>,
    /// The optional display text's span, when the tag wrote one.
    pub label_range: Option<TextRange>,
    /// The target's shape, before resolution.
    pub target: DocLinkTarget,
    /// The optional display text, as a reader should see it: a label that wraps
    /// to a second comment line has that line's gutter folded away, while
    /// [`label_range`](Self::label_range) stays the author's own bytes.
    pub label: Option<String>,
}

/// The schemes this model refuses to read as symbol targets even though they
/// are written without `//`.
///
/// These are exactly the references a documentation renderer must not turn
/// into a link (a `javascript:`/`data:` payload, a private editor command, a
/// mail address, a phone number), plus `file:`. A scheme written *with* `//`
/// is refused by shape and needs no list entry.
pub(super) const NON_SYMBOL_SCHEMES: &[&str] = &[
    "command",
    "data",
    "file",
    "javascript",
    "mailto",
    "tel",
    "vbscript",
];

/// Every well-formed inline link tag inside `comment`, in source order.
///
/// `comment` is the byte range of one documentation block — the caller decides
/// which comments are documentation (see [`super::block_comments`]) — and the
/// returned spans are absolute offsets into `text`, so a CRLF file, a
/// multi-line tag, a CJK or emoji prefix and an adjacent `{@link}{@link}` pair
/// all report the author's own coordinates.
pub fn parse_links(text: &str, comment: TextRange) -> Vec<DocLink> {
    let start = usize::from(comment.start());
    let end = usize::from(comment.end()).min(text.len());
    if start >= end {
        return Vec::new();
    }
    let Some(slice) = text.get(start..end) else {
        return Vec::new();
    };
    let bytes = slice.as_bytes();
    let mut links = Vec::new();
    let mut cursor = 0usize;
    while cursor < bytes.len() {
        if bytes[cursor] != b'{' {
            cursor += 1;
            continue;
        }
        match tag_at(slice, cursor, start) {
            Some((link, next)) => {
                links.push(link);
                cursor = next;
            }
            None => cursor += 1,
        }
    }
    links
}

/// The tag starting at `open`, with the offset scanning resumes at: the byte
/// after its closing brace, so adjacent tags are all seen.
fn tag_at(slice: &str, open: usize, base: usize) -> Option<(DocLink, usize)> {
    let bytes = slice.as_bytes();
    if bytes.get(open) != Some(&b'{') || bytes.get(open + 1) != Some(&b'@') {
        return None;
    }
    let name_start = open + 2;
    let mut cursor = name_start;
    while cursor < bytes.len() && bytes[cursor].is_ascii_alphanumeric() {
        cursor += 1;
    }
    if cursor == name_start {
        return None;
    }
    let kind = InlineTagKind::from_name(&slice[name_start..cursor])?;
    // The tag name must be a whole word followed by the target's whitespace: a
    // `{@linkx` introducer is a different tag, not this one with a suffix.
    if !bytes.get(cursor).is_some_and(u8::is_ascii_whitespace) {
        return None;
    }
    let body_start = cursor;
    let mut scan = body_start;
    let close = loop {
        match bytes.get(scan) {
            None | Some(b'{') => return None,
            Some(b'}') => break scan,
            Some(_) => scan += 1,
        }
    };
    let raw = &slice[body_start..close];
    let lead = raw.len() - raw.trim_start().len();
    let body = raw.trim();
    if body.is_empty() {
        return None;
    }
    let body_at = body_start + lead;
    let separator = target_separator(body);
    let target_end = separator.unwrap_or(body.len());
    let target_text = &body[..target_end];
    if target_text.is_empty() {
        return None;
    }
    let target_at = base + body_at;
    let (target, module_range, symbol_range) = classify(target_text, target_at);
    let member_range = member_span(target_text, target_at);
    let (label, label_range) = match separator {
        Some(at) => {
            let after = &body[at..];
            let separator_len = after.chars().next().map_or(0, char::len_utf8);
            let tail = &after[separator_len..];
            let tail_lead = tail.len() - tail.trim_start().len();
            let trimmed = tail.trim();
            if trimmed.is_empty() {
                (None, None)
            } else {
                let label_at = base + body_at + at + separator_len + tail_lead;
                (
                    Some(display_label(trimmed)),
                    Some(span(label_at, trimmed.len())),
                )
            }
        }
        None => (None, None),
    };
    Some((
        DocLink {
            kind,
            range: span(base + open, close + 1 - open),
            tag_range: span(base + name_start, cursor - name_start),
            target_range: span(target_at, target_text.len()),
            module_range,
            symbol_range,
            member_range,
            label_range,
            target,
            label,
        },
        close + 1,
    ))
}

/// The `#`/`~` member token inside a target, up to its signature or the next
/// separator. `None` when the target names no member.
fn member_span(target: &str, at: usize) -> Option<TextRange> {
    let (separator, length) = target
        .find('#')
        .map(|index| (index, 1))
        .or_else(|| target.find('~').map(|index| (index, 1)))?;
    let start = separator + length;
    let member = &target[start..];
    let end = member.find(['(', '.', '#', '~']).unwrap_or(member.len());
    (end > 0).then(|| span(at + start, end))
}

/// The end of an inline target, allowing whitespace inside a member signature.
fn target_separator(body: &str) -> Option<usize> {
    let mut round = 0usize;
    let mut square = 0usize;
    let mut angle = 0usize;
    for (at, character) in body.char_indices() {
        match character {
            '(' => round += 1,
            ')' => round = round.saturating_sub(1),
            '[' => square += 1,
            ']' => square = square.saturating_sub(1),
            '<' => angle += 1,
            '>' => angle = angle.saturating_sub(1),
            '|' if round == 0 && square == 0 && angle == 0 => return Some(at),
            character if character.is_whitespace() && round == 0 && square == 0 && angle == 0 => {
                return Some(at);
            }
            _ => {}
        }
    }
    None
}

/// A target's text classified, with the module and symbol spans the target
/// wrote (`None` for the shapes that name no symbol).
fn classify(target: &str, at: usize) -> (DocLinkTarget, Option<TextRange>, Option<TextRange>) {
    if let Some((colon, scheme)) = scheme_of(target) {
        if target[colon + 1..].starts_with("//") {
            return if scheme.eq_ignore_ascii_case("http") || scheme.eq_ignore_ascii_case("https") {
                (
                    DocLinkTarget::Url {
                        url: target.to_string(),
                    },
                    None,
                    None,
                )
            } else {
                (
                    DocLinkTarget::Scheme {
                        scheme: scheme.to_string(),
                    },
                    None,
                    None,
                )
            };
        }
        if NON_SYMBOL_SCHEMES
            .iter()
            .any(|known| scheme.eq_ignore_ascii_case(known))
        {
            return (
                DocLinkTarget::Scheme {
                    scheme: scheme.to_string(),
                },
                None,
                None,
            );
        }
    }
    match target.find(':') {
        Some(colon)
            if colon > 0
                && !target[..colon]
                    .bytes()
                    .any(|byte| matches!(byte, b'#' | b'~' | b'(')) =>
        {
            let module = &target[..colon];
            let symbol = &target[colon + 1..];
            (
                DocLinkTarget::ModuleSymbol {
                    module: module.to_string(),
                    symbol: symbol.to_string(),
                },
                Some(span(at, colon)),
                (!symbol.is_empty()).then(|| span(at + colon + 1, symbol.len())),
            )
        }
        // A leading `:` names no module to resolve in, and a target with no
        // colon at all is a local name; both are reported as the local name
        // they spell, so resolution answers an honest "unresolved" rather than
        // a module this parser invented.
        _ => {
            let (head_at, head_len) = local_head(target);
            (
                DocLinkTarget::Local {
                    name: target.to_string(),
                },
                None,
                Some(span(at + head_at, head_len)),
            )
        }
    }
}

/// The declaration root of a local JSDoc target.
///
/// `NavPathStack#replacePath(info: NavPathInfo)` names the class for a
/// reference even though the link's display target includes a member and its
/// signature. A plain dotted name remains whole because each segment is part of
/// the declaration identity this model resolves.
pub(super) fn local_head(target: &str) -> (usize, usize) {
    let Some(end) = target.find(['#', '~', '(']) else {
        return (0, target.len());
    };
    let head = &target[..end];
    let start = head.rfind('.').map_or(0, |dot| dot + 1);
    (start, head.len().saturating_sub(start))
}

/// The display text of a label written across one or more comment lines.
///
/// The **span** returned beside this is always the author's own bytes; this
/// string is the label as a reader should see it, so a label that wraps to a
/// second comment line has that line's gutter and break folded away instead of
/// carrying a literal `*` into a hover. Only a `*` that is followed by
/// whitespace (or ends the line) is a gutter — a label that really starts with
/// an emphasis marker (`*emphasis*`) keeps it.
fn display_label(raw: &str) -> String {
    raw.lines()
        .map(|line| {
            let line = line.trim_start();
            match line.strip_prefix('*') {
                Some(rest) if rest.is_empty() || rest.starts_with(char::is_whitespace) => {
                    rest.trim()
                }
                _ => line.trim(),
            }
        })
        .filter(|line| !line.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}

/// The `scheme:` prefix of `target`, as `(colon index, scheme)`.
///
/// A scheme is `[A-Za-z][A-Za-z0-9+.-]*` followed by `:`; the caller decides
/// what the prefix means (a URL, a refused reference, or the documentation's
/// `module:symbol` separator).
fn scheme_of(target: &str) -> Option<(usize, &str)> {
    let bytes = target.as_bytes();
    if !bytes.first().is_some_and(u8::is_ascii_alphabetic) {
        return None;
    }
    let mut cursor = 1usize;
    while cursor < bytes.len()
        && (bytes[cursor].is_ascii_alphanumeric() || matches!(bytes[cursor], b'+' | b'.' | b'-'))
    {
        cursor += 1;
    }
    (bytes.get(cursor) == Some(&b':')).then(|| (cursor, &target[..cursor]))
}

/// A byte span at `at` of `len` bytes.
fn span(at: usize, len: usize) -> TextRange {
    TextRange::new((at as u32).into(), ((at + len) as u32).into())
}
