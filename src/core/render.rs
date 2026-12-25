//! Digest rendering (text and XML), token estimation, and output size cap enforcement.

use std::convert::Infallible;
use std::ops::Range;

use crate::core::config::DigestFormat;
use crate::core::error::DomainError;
use crate::core::selector::{Collection, output_too_large_error};

/// Fast byte-level token heuristic constant for English text and source code.
const ASCII_BYTES_PER_TOKEN: usize = 4;

const _: () = assert!(ASCII_BYTES_PER_TOKEN > 0);

/// Failure from streaming digest rendering: either the output budget overflowed or the caller's
/// sink returned an error.
#[derive(Debug)]
pub(crate) enum RenderError<E> {
    Domain(DomainError),
    Sink(E),
}

enum SinkErr<E> {
    Overflow,
    Sink(E),
}

/// Associative byte-level token estimator across arbitrary chunk boundaries.
#[derive(Clone, Copy, Default)]
struct TokenCounter {
    ascii_bytes: usize,
    non_ascii_chars: usize,
    saw_any: bool,
}

impl TokenCounter {
    fn push(mut self, bytes: &[u8]) -> Self {
        if bytes.is_empty() {
            return self;
        }
        self.saw_any = true;
        for &b in bytes {
            if b.is_ascii() {
                self.ascii_bytes += 1;
            } else if b >= 0xC0 {
                self.non_ascii_chars += 1;
            }
        }
        self
    }

    const fn finish(self) -> usize {
        if !self.saw_any {
            return 0;
        }
        let total = (self.ascii_bytes / ASCII_BYTES_PER_TOKEN) + self.non_ascii_chars;
        if total == 0 { 1 } else { total }
    }
}

/// Pre-charges every emitted slice against `limit` before invoking `sink`, updating `tokens` only
/// for accepted slices.
struct BoundedSink<F> {
    sink: F,
    written: u64,
    limit: u64,
    tokens: TokenCounter,
}

impl<F, E> BoundedSink<F>
where
    F: FnMut(&[u8]) -> Result<(), E>,
{
    fn new(limit: u64, sink: F) -> Self {
        Self {
            sink,
            written: 0,
            limit,
            tokens: TokenCounter::default(),
        }
    }
}

fn push_sink<F, E>(out: &mut BoundedSink<F>, slice: impl AsRef<[u8]>) -> Result<(), SinkErr<E>>
where
    F: FnMut(&[u8]) -> Result<(), E>,
{
    let bytes = slice.as_ref();
    let remaining = out.limit.saturating_sub(out.written);
    if (bytes.len() as u64) > remaining {
        return Err(SinkErr::Overflow);
    }
    (out.sink)(bytes).map_err(SinkErr::Sink)?;
    out.written += bytes.len() as u64;
    out.tokens = out.tokens.push(bytes);
    Ok(())
}

/// Token estimation heuristic calculating ASCII bytes and non-ASCII character counts.
#[cfg(test)]
#[must_use]
fn estimate_tokens(bytes: &[u8]) -> usize {
    TokenCounter::default().push(bytes).finish()
}

/// Fails fast when raw collected bytes already exceed `max_output_size` (rendering can only grow
/// bytes), allowing `collection` and `collection_with` to abort before allocating or streaming.
///
/// # Errors
///
/// Returns [`DomainError::OutputTooLarge`] if `collection.total_bytes() > max_output_size`.
fn check_budget(collection: &Collection, max_output_size: u64) -> Result<(), DomainError> {
    if u64::try_from(collection.total_bytes()).unwrap_or(u64::MAX) > max_output_size {
        return Err(output_too_large_error(max_output_size, collection.iter()));
    }
    Ok(())
}

fn render_unchecked<E>(
    collection: &Collection,
    format: DigestFormat,
    max_output_size: u64,
    sink: impl FnMut(&[u8]) -> Result<(), E>,
) -> Result<usize, RenderError<E>> {
    let mut out = BoundedSink::new(max_output_size, sink);
    render_digest(&mut out, collection, format).map_err(|err| match err {
        SinkErr::Overflow => {
            RenderError::Domain(output_too_large_error(max_output_size, collection.iter()))
        }
        SinkErr::Sink(e) => RenderError::Sink(e),
    })?;
    Ok(out.tokens.finish())
}

/// Streams collected files into `sink`, enforcing `max_output_size` and returning the estimated
/// token count.
///
/// # Output Size Invariant
///
/// 1. `Selector::push_file` checks the stored-byte total against `max_output_size` early.
/// 2. [`collection_with`] fails fast when `total_bytes() > max_output_size` (rendering can only grow bytes).
/// 3. [`BoundedSink`] checks remaining budget *before* forwarding each slice to `sink`.
///
/// Soundness requires `rendered_bytes >= raw_bytes` (`files.total_bytes()`): text adds framing/headers/tree,
/// and XML escapes or sanitizes bytes without shrinking length.
///
/// # Errors
///
/// Returns [`RenderError::Domain`] with [`DomainError::OutputTooLarge`] if output exceeds
/// `max_output_size`, or [`RenderError::Sink`] if `sink` returns an error.
pub(crate) fn collection_with<E>(
    collection: &Collection,
    format: DigestFormat,
    max_output_size: u64,
    sink: impl FnMut(&[u8]) -> Result<(), E>,
) -> Result<usize, RenderError<E>> {
    check_budget(collection, max_output_size).map_err(RenderError::Domain)?;
    render_unchecked(collection, format, max_output_size, sink)
}

/// Renders collected files into an in-memory buffer `(bytes, estimated_tokens)`, enforcing
/// `max_output_size`.
///
/// # Errors
///
/// Returns [`DomainError::OutputTooLarge`] if output exceeds `max_output_size`.
pub(crate) fn collection(
    collection: &Collection,
    format: DigestFormat,
    max_output_size: u64,
) -> Result<(Vec<u8>, usize), DomainError> {
    check_budget(collection, max_output_size)?;
    let extra = match format {
        DigestFormat::Text => collection.len().saturating_mul(128).saturating_add(4096),
        DigestFormat::Xml => (collection.total_bytes() / 16)
            .saturating_add(collection.len().saturating_mul(64))
            .saturating_add(4096),
    };
    let max_capacity = usize::try_from(max_output_size).unwrap_or(usize::MAX);
    let capacity = collection
        .total_bytes()
        .saturating_add(extra)
        .min(max_capacity);
    let mut buf = Vec::with_capacity(capacity);
    let estimated_tokens = render_unchecked(collection, format, max_output_size, |chunk| {
        buf.extend_from_slice(chunk);
        Ok::<(), Infallible>(())
    })
    .map_err(|err| match err {
        RenderError::Domain(domain) => domain,
        RenderError::Sink(never) => match never {},
    })?;
    Ok((buf, estimated_tokens))
}

fn render_digest<F, E>(
    out: &mut BoundedSink<F>,
    collection: &Collection,
    format: DigestFormat,
) -> Result<(), SinkErr<E>>
where
    F: FnMut(&[u8]) -> Result<(), E>,
{
    let subpath = collection.subpath().map(std::ops::Deref::deref);
    match format {
        DigestFormat::Text => {
            push_sink(out, "Repository: ")?;
            write_escaped(out, collection.label(), &HEADER_ESCAPE)?;
            push_sink(out, "\n")?;
            for (prefix, value) in [
                ("Revision: ", collection.revision()),
                ("Subpath: ", subpath),
            ] {
                if let Some(val) = value {
                    push_sink(out, prefix)?;
                    write_escaped(out, val, &HEADER_ESCAPE)?;
                    push_sink(out, "\n")?;
                }
            }
            push_sink(out, "Files: ")?;
            push_sink(out, collection.len().to_string())?;
            push_sink(out, "\nSkipped: ")?;
            push_sink(out, collection.skipped().to_string())?;
            push_sink(out, "\n\nDirectory structure:\n")?;
            render_tree(out, collection, &HEADER_ESCAPE)?;
            push_sink(out, "\nFiles:\n\n")?;
            for file in collection.iter() {
                push_sink(
                    out,
                    "==================================================\nFILE: ",
                )?;
                write_escaped(out, file.path, &HEADER_ESCAPE)?;
                push_sink(
                    out,
                    "\n==================================================\n\n",
                )?;
                if !file.content.is_empty() {
                    push_sink(out, file.content.as_bytes())?;
                    if !file.content.ends_with('\n') {
                        push_sink(out, "\n")?;
                    }
                    push_sink(out, "\n")?;
                }
            }
            Ok(())
        }
        DigestFormat::Xml => {
            push_sink(out, "<repository name=\"")?;
            write_escaped(out, collection.label(), &XML_SINGLE_LINE_ESCAPE)?;
            for (attr, value) in [
                ("\" revision=\"", collection.revision()),
                ("\" subpath=\"", subpath),
            ] {
                if let Some(val) = value {
                    push_sink(out, attr)?;
                    write_escaped(out, val, &XML_SINGLE_LINE_ESCAPE)?;
                }
            }
            push_sink(out, "\">\n<directory_structure>\n")?;
            render_tree(out, collection, &XML_TREE_ESCAPE)?;
            push_sink(out, "</directory_structure>\n<files>\n")?;
            for file in collection.iter() {
                push_sink(out, "<file path=\"")?;
                write_escaped(out, file.path, &XML_SINGLE_LINE_ESCAPE)?;
                push_sink(out, "\">\n")?;
                if !file.content.is_empty() {
                    write_escaped(out, file.content, &XML_BODY_ESCAPE)?;
                    if !file.content.ends_with('\n') {
                        push_sink(out, "\n")?;
                    }
                }
                push_sink(out, "</file>\n")?;
            }
            push_sink(out, "</files>\n</repository>\n")
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
enum Escape {
    Pass = 0,
    Backslash,
    Cr,
    Lf,
    Replacement,
    Quot,
    Amp,
    Lt,
    Gt,
    XmlTab,
    XmlLf,
    XmlCr,
    NoncharacterLead,
}

impl Escape {
    const fn replacement(self) -> &'static str {
        match self {
            Self::Backslash => "\\\\",
            Self::Cr => "\\r",
            Self::Lf => "\\n",
            Self::Replacement => "\u{FFFD}",
            Self::Quot => "&quot;",
            Self::Amp => "&amp;",
            Self::Lt => "&lt;",
            Self::Gt => "&gt;",
            Self::XmlTab => "&#9;",
            Self::XmlLf => "&#10;",
            Self::XmlCr => "&#13;",
            Self::Pass | Self::NoncharacterLead => "",
        }
    }
}

#[must_use]
const fn header_tag(b: u8) -> Escape {
    match b {
        b'\\' => Escape::Backslash,
        b'\r' => Escape::Cr,
        b'\n' => Escape::Lf,
        0x00..=0x08 | 0x0B | 0x0C | 0x0E..=0x1F | 0x7F => Escape::Replacement,
        _ => Escape::Pass,
    }
}

#[must_use]
const fn xml_body_tag(b: u8) -> Escape {
    match b {
        0x00..=0x08 | 0x0B | 0x0C | 0x0E..=0x1F => Escape::Replacement,
        b'&' => Escape::Amp,
        b'<' => Escape::Lt,
        b'>' => Escape::Gt,
        0xEF => Escape::NoncharacterLead,
        _ => Escape::Pass,
    }
}

#[must_use]
const fn xml_single_line_tag(b: u8) -> Escape {
    match b {
        b'\t' => Escape::XmlTab,
        b'\n' => Escape::XmlLf,
        b'\r' => Escape::XmlCr,
        b'"' => Escape::Quot,
        b'>' => Escape::Pass,
        _ => xml_body_tag(b),
    }
}

/// Element-content escaping for tree labels (`<directory_structure>`): escape `\n`/`\r` to
/// preserve the single-line tree invariant, and reuse the body table for `&`/`<`/`>` and
/// disallowed XML characters. Tabs and quotes pass through verbatim.
const fn xml_tree_tag(b: u8) -> Escape {
    match b {
        b'\n' => Escape::XmlLf,
        b'\r' => Escape::XmlCr,
        _ => xml_body_tag(b),
    }
}

macro_rules! escape_table {
    ($fn:ident) => {{
        let mut table = [Escape::Pass; 256];
        let mut b = 0usize;
        while b < 256 {
            #[expect(
                clippy::cast_possible_truncation,
                reason = "loop index b is bounded to 0..256"
            )]
            {
                table[b] = $fn(b as u8);
            }
            b += 1;
        }
        table
    }};
}

const HEADER_ESCAPE: [Escape; 256] = escape_table!(header_tag);
const XML_BODY_ESCAPE: [Escape; 256] = escape_table!(xml_body_tag);
const XML_SINGLE_LINE_ESCAPE: [Escape; 256] = escape_table!(xml_single_line_tag);
const XML_TREE_ESCAPE: [Escape; 256] = escape_table!(xml_tree_tag);

fn find_special(bytes: &[u8], mut i: usize, escape_table: &[Escape; 256]) -> usize {
    while let Some(chunk) = bytes.get(i..i + 8) {
        let mask = chunk
            .iter()
            .fold(0u8, |state, &b| state | (escape_table[b as usize] as u8));
        if mask != 0 {
            break;
        }
        i += 8;
    }
    while i < bytes.len() && escape_table[bytes[i] as usize] == Escape::Pass {
        i += 1;
    }
    i
}
fn write_escaped<F, E>(
    out: &mut BoundedSink<F>,
    value: &str,
    escape_table: &[Escape; 256],
) -> Result<(), SinkErr<E>>
where
    F: FnMut(&[u8]) -> Result<(), E>,
{
    let bytes = value.as_bytes();
    let mut last = 0;
    let mut i = 0;
    while i < bytes.len() {
        i = find_special(bytes, i, escape_table);
        if i == bytes.len() {
            break;
        }
        let tag = escape_table[bytes[i] as usize];
        let (repl, width) = if tag == Escape::NoncharacterLead {
            if matches!(bytes.get(i + 1..i + 3), Some(&[0xBF, 0xBE | 0xBF])) {
                ("\u{FFFD}", 3)
            } else {
                i += 1;
                continue;
            }
        } else {
            (tag.replacement(), 1)
        };
        push_sink(out, &bytes[last..i])?;
        push_sink(out, repl)?;
        i += width;
        last = i;
    }
    push_sink(out, &bytes[last..])
}

const TREE_BRANCH: &str = "├── ";
const TREE_LAST: &str = "└── ";
const TREE_VERTICAL: &str = "│   ";
const TREE_SPACE: &str = "    ";

/// Renders the tree of pre-sorted files using the caller's escape lookup table.
fn render_tree<F, E>(
    out: &mut BoundedSink<F>,
    collection: &Collection,
    escape_table: &[Escape; 256],
) -> Result<(), SinkErr<E>>
where
    F: FnMut(&[u8]) -> Result<(), E>,
{
    let mut prefix = String::new();
    render_level(
        out,
        collection,
        0..collection.len(),
        0,
        &mut prefix,
        escape_table,
    )
}

fn render_level<F, E>(
    out: &mut BoundedSink<F>,
    collection: &Collection,
    range: Range<usize>,
    offset: usize,
    prefix: &mut String,
    escape_table: &[Escape; 256],
) -> Result<(), SinkErr<E>>
where
    F: FnMut(&[u8]) -> Result<(), E>,
{
    let mut i = range.start;
    while i < range.end {
        let first_path = collection.path_at(i);
        let (name, is_dir) = component_at_offset(first_path, offset);
        let start = i;
        i += 1;
        if is_dir {
            // Paths in this range already share the prefix before `offset`.
            let dir_prefix = &first_path[offset..=(offset + name.len())];
            while i < range.end && collection.path_at(i)[offset..].starts_with(dir_prefix) {
                i += 1;
            }
        }
        let end = i;
        let is_last = end == range.end;

        push_sink(out, prefix.as_str())?;
        push_sink(out, if is_last { TREE_LAST } else { TREE_BRANCH })?;
        write_escaped(out, name, escape_table)?;

        if is_dir {
            push_sink(out, b"/\n")?;
            let saved_len = prefix.len();
            prefix.push_str(if is_last { TREE_SPACE } else { TREE_VERTICAL });
            render_level(
                out,
                collection,
                start..end,
                offset + name.len() + 1,
                prefix,
                escape_table,
            )?;
            prefix.truncate(saved_len);
        } else {
            push_sink(out, b"\n")?;
        }
    }

    Ok(())
}

/// Returns the path component at `offset` and whether `/` follows it.
///
/// # Panics
///
/// Panics if `offset` is off a char boundary or empty; unreachable for [`Collection`] (`NormalizedPath`, I-01).
#[must_use]
fn component_at_offset(path: &str, offset: usize) -> (&str, bool) {
    let remainder = &path[offset..];
    assert!(
        !remainder.is_empty(),
        "invariant: NormalizedPath extends past every tree offset"
    );
    remainder
        .split_once('/')
        .map_or((remainder, false), |(name, _)| (name, true))
}

#[cfg(test)]
mod tests {
    use super::*;

    use crate::ErrorDetail;
    use crate::core::normalized_path;
    use crate::core::path::Subpath;
    use crate::core::policy::{
        Limits, MAX_FILE_SIZE_USIZE, MAX_OUTPUT_SIZE, MAX_OUTPUT_SIZE_USIZE,
    };
    use crate::core::selector::{FileRecord, Selector};

    fn collection_with_subpath(
        label: &str,
        revision: Option<&str>,
        subpath: Option<Subpath>,
        files: &[FileRecord<'_>],
        skipped: usize,
    ) -> Result<Collection, DomainError> {
        let mut selector = Selector::with_limits(Limits::default());
        for file in files {
            selector = selector
                .admit(normalized_path(file.path))?
                .observe(Some(file.content.as_bytes()))?;
        }
        for _ in 0..skipped {
            selector = selector.admit_unstorable();
        }
        selector.finish(label.to_string(), revision.map(str::to_string), subpath)
    }

    #[test]
    fn render_fails_at_every_write_position_within_its_limit() -> Result<(), DomainError> {
        // Every write (framing, header, tree, escaped body) must propagate a limit failure.
        let collection = collection_with_subpath(
            "repo",
            Some("abc123"),
            None,
            &[
                FileRecord {
                    path: "src/main.rs",
                    content: "fn main() {}\r\n",
                },
                FileRecord {
                    path: "src/a&b/c.txt",
                    content: "a < b & \"c\" 'd'\u{FFFE}\x0C tail",
                },
                FileRecord {
                    path: "README.md",
                    content: "héllo 한글 🦀\n",
                },
            ],
            1,
        )?;

        for format in [DigestFormat::Text, DigestFormat::Xml] {
            let render_at = |limit: u64| {
                let mut buf = Vec::new();
                let mut out = BoundedSink::new(limit, |chunk| {
                    buf.extend_from_slice(chunk);
                    Ok::<(), Infallible>(())
                });
                render_digest(&mut out, &collection, format)
                    .ok()
                    .map(|()| buf)
            };
            let full = render_at(u64::MAX).expect("unlimited render succeeds");
            assert!(
                full.len() >= collection.total_bytes(),
                "{format:?}: rendered length ({}) < raw bytes ({})",
                full.len(),
                collection.total_bytes()
            );
            for limit in 0..full.len() as u64 {
                assert!(render_at(limit).is_none(), "{format:?} limit {limit}");
            }
            let exact = render_at(full.len() as u64).expect("exact limit succeeds");
            assert_eq!(exact, full, "{format:?}");
        }
        Ok(())
    }

    #[test]
    fn render_enforces_output_size_cap() -> Result<(), DomainError> {
        // Fill the storage cap with valid-sized files, so `Selector` accepts them and render framing exceeds it.
        let chunk = "x".repeat(MAX_FILE_SIZE_USIZE);
        let full_chunks = MAX_OUTPUT_SIZE_USIZE / MAX_FILE_SIZE_USIZE - 1;
        let mut selector = Selector::with_limits(Limits::default());
        let mut remaining = MAX_OUTPUT_SIZE_USIZE;
        for index in 0..full_chunks {
            let name = format!("chunk_{index:02}.txt");
            remaining -= name.len() + chunk.len();
            selector = selector
                .admit(normalized_path(&name))?
                .observe(Some(chunk.as_bytes()))?;
        }
        let tail_name = "large.txt";
        let tail_content = "x".repeat(remaining - tail_name.len());
        selector = selector
            .admit(normalized_path(tail_name))?
            .observe(Some(tail_content.as_bytes()))?;
        let collection = selector.finish("repo".into(), None, None)?;
        match super::collection(&collection, DigestFormat::Text, MAX_OUTPUT_SIZE) {
            Err(DomainError::OutputTooLarge(err)) => {
                assert_ne!(err.largest, [] as [(ErrorDetail, usize); 0]);
            }
            other => panic!("expected OutputTooLarge, got {other:?}"),
        }
        Ok(())
    }

    fn render_collection_str(
        collection: &Collection,
        format: DigestFormat,
    ) -> Result<String, Box<dyn std::error::Error>> {
        let (bytes, _) = super::collection(collection, format, MAX_OUTPUT_SIZE)?;
        Ok(String::from_utf8(bytes)?)
    }

    #[test]
    fn format_escaping_and_control_character_policy() -> Result<(), Box<dyn std::error::Error>> {
        let raw_ansi = "\x1b[31mRed Alert\x1b[0m\tTabbed\r\nNewline";
        let files = [FileRecord {
            path: "ansi.txt",
            content: raw_ansi,
        }];

        let text_rendered = render_digest_str(DigestFormat::Text, "repo", None, &files, 0).unwrap();
        assert!(
            text_rendered.contains(raw_ansi),
            "Text format must preserve raw ANSI/control characters for LLM fidelity"
        );

        let xml_str = render_digest_str(DigestFormat::Xml, "repo", None, &files, 0).unwrap();
        assert!(
            !xml_str.contains('\x1b'),
            "XML format must not emit raw ASCII ESC"
        );
        assert!(
            xml_str.contains("\u{FFFD}[31mRed Alert\u{FFFD}[0m\tTabbed\r\nNewline"),
            "XML format must sanitize ESC to replacement char while preserving valid whitespace"
        );

        let scoped_collection = collection_with_subpath(
            "repo",
            None,
            Some(Subpath::new("crates/core").unwrap()),
            &files,
            0,
        )?;
        let scoped_text = render_collection_str(&scoped_collection, DigestFormat::Text)?;
        assert!(scoped_text.contains("Repository: repo\nSubpath: crates/core\n"));
        let scoped_xml = render_collection_str(&scoped_collection, DigestFormat::Xml)?;
        assert!(scoped_xml.contains("<repository name=\"repo\" subpath=\"crates/core\">"));

        let tree_files = [FileRecord {
            path: "dir\\name/file<name>.txt",
            content: "",
        }];
        for (format, tree) in [
            (
                DigestFormat::Text,
                "└── dir\\\\name/\n    └── file<name>.txt\n",
            ),
            (
                DigestFormat::Xml,
                "└── dir\\name/\n    └── file&lt;name&gt;.txt\n",
            ),
        ] {
            let digest = render_digest_str(format, "repo", None, &tree_files, 0).unwrap();
            assert!(digest.contains(tree), "{format:?}: {digest}");
        }

        let revision = "feature\\x\r\nFiles: 9";
        let rendered = render_digest_str(
            DigestFormat::Text,
            "repo",
            Some(revision),
            &[FileRecord {
                path: "x\x1b]0;title\x07.md",
                content: "content\n",
            }],
            0,
        )
        .unwrap();
        assert_eq!(
            rendered.lines().nth(1),
            Some("Revision: feature\\\\x\\r\\nFiles: 9")
        );
        assert!(!rendered.contains(revision));
        assert!(!rendered.contains('\x1b'));
        assert!(!rendered.contains('\x07'));
        assert!(rendered.contains("x\u{FFFD}]0;title\u{FFFD}.md"));

        let xml_attr_files = [FileRecord {
            path: "dir\nname\r\t\\back/file.rs",
            content: "fn main() {\n\tprintln!(\"hello\");\r\n}\n",
        }];
        let xml_attr_str = render_digest_str(
            DigestFormat::Xml,
            "my\trepo\n",
            Some("rev\r\n1"),
            &xml_attr_files,
            0,
        )
        .unwrap();
        let expected_xml_attr = "\
<repository name=\"my&#9;repo&#10;\" revision=\"rev&#13;&#10;1\">
<directory_structure>
└── dir&#10;name&#13;\t\\back/
    └── file.rs
</directory_structure>
<files>
<file path=\"dir&#10;name&#13;&#9;\\back/file.rs\">
fn main() {\n\tprintln!(\"hello\");\r\n}
</file>
</files>
</repository>
";
        assert_eq!(xml_attr_str, expected_xml_attr);

        Ok(())
    }

    #[test]
    fn xml_body_keeps_quotes_literal_and_tree_keeps_tabs() -> Result<(), Box<dyn std::error::Error>>
    {
        // Regression for minimal escaping: element content must not escape `"`/`'`
        // (allowed verbatim in XML 1.0 content), and tree labels must not escape `\t`
        // (no attribute whitespace normalization applies to element content).
        let xml = render_digest_str(
            DigestFormat::Xml,
            "repo",
            None,
            &[FileRecord {
                path: "a\tb.txt",
                content: "say \"hi\" and 'bye'\n",
            }],
            0,
        )
        .unwrap();
        assert!(
            xml.contains("say \"hi\" and 'bye'"),
            "body quotes must stay literal: {xml}"
        );
        assert!(
            xml.contains("└── a\tb.txt"),
            "tree tab must stay literal: {xml}"
        );
        assert!(!xml.contains("&quot;"));
        assert!(!xml.contains("&apos;"));
        Ok(())
    }

    #[test]
    fn collection_fails_fast_when_raw_bytes_exceed_limit() -> Result<(), DomainError> {
        // rendered_bytes >= raw_bytes, so a limit below `total_bytes()` must fail without rendering.
        let big = "x".repeat(100);
        let collection = collection_with_subpath(
            "repo",
            None,
            None,
            &[FileRecord {
                path: "big.txt",
                content: &big,
            }],
            0,
        )?;
        match super::collection(&collection, DigestFormat::Text, 50) {
            Err(DomainError::OutputTooLarge(_)) => {}
            other => panic!("expected OutputTooLarge, got {other:?}"),
        }
        Ok(())
    }

    #[test]
    fn estimate_tokens_matches_reference_definition() {
        // Independent reference oracle across byte distributions and lengths.
        fn reference(bytes: &[u8]) -> usize {
            if bytes.is_empty() {
                return 0;
            }
            let ascii = bytes.iter().filter(|&&b| b < 0x80).count();
            let lead = bytes.iter().filter(|&&b| b >= 0xC0).count();
            (ascii / ASCII_BYTES_PER_TOKEN + lead).max(1)
        }

        assert_eq!(estimate_tokens(b""), 0);
        assert_eq!(estimate_tokens(b"a"), 1);
        assert_eq!(estimate_tokens(b"abc"), 1);
        assert_eq!(estimate_tokens(b"abcd"), 1);
        assert_eq!(estimate_tokens(b"abcde"), 1);
        assert_eq!(estimate_tokens(b"abcdefgh"), 2);
        // Korean text "안녕하세요" (5 characters, 15 UTF-8 bytes) -> 5 tokens
        assert_eq!(estimate_tokens("안녕하세요".as_bytes()), 5);
        // "Hello 안녕하세요" -> 6 ASCII bytes (1 token) + 5 Korean chars (5 tokens) = 6 tokens
        assert_eq!(estimate_tokens("Hello 안녕하세요".as_bytes()), 6);

        for len in [1usize, 2, 3, 5, 64, 255, 4096, 4097] {
            let cycled: Vec<u8> = (0..=255u8).cycle().take(len).collect();
            assert_eq!(estimate_tokens(&cycled), reference(&cycled), "len {len}");
        }
        for value in 0..=255u8 {
            for len in [1, 2, 3, 64, 4097] {
                let uniform = vec![value; len];
                assert_eq!(
                    estimate_tokens(&uniform),
                    reference(&uniform),
                    "byte {value:#04x}, len {len}"
                );
            }
        }
    }

    fn escape_with(escape_table: &[Escape; 256], value: &str) -> String {
        let mut buf = Vec::new();
        let mut out = BoundedSink::new(MAX_OUTPUT_SIZE, |chunk| {
            buf.extend_from_slice(chunk);
            Ok::<(), Infallible>(())
        });
        write_escaped(&mut out, value, escape_table).ok().unwrap();
        String::from_utf8(buf).unwrap()
    }

    #[test]
    fn escaping_examples_match_documented_tables() {
        // Literal anchors for the per-character models in `properties`.
        let cases: &[(&[Escape; 256], &str, &str)] = &[
            (&XML_BODY_ESCAPE, "", ""),
            (&XML_BODY_ESCAPE, "plain text", "plain text"),
            (&XML_BODY_ESCAPE, "plain text\n", "plain text\n"),
            (&XML_BODY_ESCAPE, "a & b < c > d", "a &amp; b &lt; c &gt; d"),
            (
                &XML_BODY_ESCAPE,
                "let x = a && b;",
                "let x = a &amp;&amp; b;",
            ),
            (
                &XML_BODY_ESCAPE,
                "<tag attr=\"val\">'hello'</tag>",
                "&lt;tag attr=\"val\"&gt;'hello'&lt;/tag&gt;",
            ),
            (&XML_BODY_ESCAPE, "hello\x0Cworld", "hello\u{FFFD}world"),
            (
                &XML_BODY_ESCAPE,
                "valid\t\n\rwhitespace",
                "valid\t\n\rwhitespace",
            ),
            (
                &XML_BODY_ESCAPE,
                "code\u{0000}\u{0001}\u{0008}\u{000B}\u{001F}",
                "code\u{FFFD}\u{FFFD}\u{FFFD}\u{FFFD}\u{FFFD}",
            ),
            (
                &XML_BODY_ESCAPE,
                "한글과 이모지 🦀 & 특수문자\n",
                "한글과 이모지 🦀 &amp; 특수문자\n",
            ),
            (
                &XML_BODY_ESCAPE,
                "끝이 개행이 아닌 &amp",
                "끝이 개행이 아닌 &amp;amp",
            ),
            (
                &XML_BODY_ESCAPE,
                "prefix \u{FFFD} & <\u{FEFF}> middle \u{FF01} suffix \u{FFFE} and \u{FFFF}",
                "prefix \u{FFFD} &amp; &lt;\u{FEFF}&gt; middle \u{FF01} suffix \u{FFFD} and \u{FFFD}",
            ),
            (&HEADER_ESCAPE, "clean_path", "clean_path"),
            (&HEADER_ESCAPE, "", ""),
            (
                &HEADER_ESCAPE,
                "a\\b\rc\nd\\\\e\r\n\x1b]0;title\x07\x7f\t",
                "a\\\\b\\rc\\nd\\\\\\\\e\\r\\n\u{FFFD}]0;title\u{FFFD}\u{FFFD}\t",
            ),
            (
                &XML_SINGLE_LINE_ESCAPE,
                "tab\tnewline\r\nquote\"amp&apos'<tag>",
                "tab&#9;newline&#13;&#10;quote&quot;amp&amp;apos'&lt;tag>",
            ),
            (&XML_TREE_ESCAPE, "a\tb\nc\rd\n", "a\tb&#10;c&#13;d&#10;"),
            (
                &XML_TREE_ESCAPE,
                "let x = a && b; \"q\" 's' <t>",
                "let x = a &amp;&amp; b; \"q\" 's' &lt;t&gt;",
            ),
        ];

        for &(escape_table, text, expected_escaped) in cases {
            assert_eq!(
                escape_with(escape_table, text),
                expected_escaped,
                "escape mismatch for {text:?}"
            );
        }
    }

    mod properties {
        use super::*;
        use proptest::prelude::*;

        /// Characters that each escaper treats specially, mixed with arbitrary ones.
        fn text() -> impl Strategy<Value = String> {
            const SPECIAL: &[char] = &[
                '<', '>', '&', '"', '\'', '\\', '\t', '\r', '\n', '\0', '\x08', '\x0b', '\x0c',
                '\x0e', '\x1f', '\x7f', '\u{FFFD}', '\u{FFFE}', '\u{FFFF}',
            ];
            prop::collection::vec(
                prop_oneof![
                    3 => any::<char>(),
                    2 => prop::sample::select(SPECIAL),
                ],
                0..48,
            )
            .prop_map(String::from_iter)
        }

        fn model_xml_body(c: char) -> String {
            match c {
                '&' => "&amp;".into(),
                '<' => "&lt;".into(),
                '>' => "&gt;".into(),
                '\0'..='\x08' | '\x0b' | '\x0c' | '\x0e'..='\x1f' | '\u{FFFE}' | '\u{FFFF}' => {
                    "\u{FFFD}".into()
                }
                c => c.to_string(),
            }
        }

        fn model_xml_single_line(c: char) -> String {
            match c {
                '\t' => "&#9;".into(),
                '\n' => "&#10;".into(),
                '\r' => "&#13;".into(),
                '"' => "&quot;".into(),
                '>' => c.to_string(),
                c => model_xml_body(c),
            }
        }

        fn model_xml_tree(c: char) -> String {
            match c {
                '\n' => "&#10;".into(),
                '\r' => "&#13;".into(),
                c => model_xml_body(c),
            }
        }

        fn model_header(c: char) -> String {
            match c {
                '\\' => "\\\\".into(),
                '\r' => "\\r".into(),
                '\n' => "\\n".into(),
                '\0'..='\x08' | '\x0b' | '\x0c' | '\x0e'..='\x1f' | '\x7f' => "\u{FFFD}".into(),
                c => c.to_string(),
            }
        }

        type Escaper = (&'static str, &'static [Escape; 256], fn(char) -> String);

        const ESCAPERS: [Escaper; 4] = [
            ("header", &HEADER_ESCAPE, model_header),
            ("xml body", &XML_BODY_ESCAPE, model_xml_body),
            (
                "xml single line",
                &XML_SINGLE_LINE_ESCAPE,
                model_xml_single_line,
            ),
            ("xml tree", &XML_TREE_ESCAPE, model_xml_tree),
        ];

        proptest! {
            #![proptest_config(crate::core::proptest_config())]

            /// Each escaper maps every character independently, as its documented table says.
            #[test]
            fn escaping_matches_the_per_character_table(value in text()) {
                for (name, escape_table, model) in ESCAPERS {
                    let expected: String = value.chars().map(model).collect();
                    prop_assert_eq!(escape_with(escape_table, &value), expected, "{}", name);
                }
            }

            /// Splitting a value at a character boundary and escaping the parts separately gives the
            /// same bytes as escaping it whole, so the three-byte `U+FFFE`/`U+FFFF` match never
            /// depends on chunking.
            #[test]
            fn escaping_commutes_with_concatenation(a in text(), b in text()) {
                let joined = format!("{a}{b}");
                for (name, special_at, _) in ESCAPERS {
                    prop_assert_eq!(
                        escape_with(special_at, &joined),
                        format!(
                            "{}{}",
                            escape_with(special_at, &a),
                            escape_with(special_at, &b)
                        ),
                        "{}",
                        name
                    );
                }
            }
        }
    }

    fn render_digest_str(
        format: DigestFormat,
        label: &str,
        revision: Option<&str>,
        files: &[FileRecord<'_>],
        skipped: usize,
    ) -> Option<String> {
        let collection =
            collection_with_subpath(label, revision, None, files, skipped).expect("valid fixture");
        let mut buf = Vec::new();
        let mut out = BoundedSink::new(MAX_OUTPUT_SIZE, |chunk| {
            buf.extend_from_slice(chunk);
            Ok::<(), Infallible>(())
        });
        render_digest(&mut out, &collection, format).ok()?;
        Some(String::from_utf8(buf).unwrap())
    }

    #[test]
    #[expect(
        clippy::too_many_lines,
        reason = "combined Text and XML golden digests"
    )]
    fn renders_text_and_xml_digests_deterministically() {
        let files = [
            FileRecord {
                path: "b.txt",
                content: "hello\n",
            },
            FileRecord {
                path: "a.txt",
                content: "world",
            },
        ];
        let collection = collection_with_subpath("my-repo", Some("v1.0"), None, &files, 2).unwrap();
        let (digest_bytes, estimated_tokens) =
            super::collection(&collection, DigestFormat::Text, MAX_OUTPUT_SIZE).unwrap();
        assert_eq!(estimated_tokens, estimate_tokens(&digest_bytes));
        let streamed_str = std::str::from_utf8(&digest_bytes).unwrap();

        let expected_text = "\
Repository: my-repo\n\
Revision: v1.0\n\
Files: 2\n\
Skipped: 2\n\
\n\
Directory structure:\n\
├── a.txt\n\
└── b.txt\n\
\n\
Files:\n\
\n\
==================================================\n\
FILE: a.txt\n\
==================================================\n\
\n\
world\n\
\n\
==================================================\n\
FILE: b.txt\n\
==================================================\n\
\n\
hello\n\
\n";
        assert_eq!(streamed_str, expected_text);

        let xml_files = [
            FileRecord {
                path: "z.txt",
                content: "z < 10",
            },
            FileRecord {
                path: "a.txt",
                content: "a & b",
            },
        ];
        let xml_str =
            render_digest_str(DigestFormat::Xml, "my-repo", Some("v1.0"), &xml_files, 1).unwrap();
        let expected_xml = "\
<repository name=\"my-repo\" revision=\"v1.0\">
<directory_structure>
├── a.txt
└── z.txt
</directory_structure>
<files>
<file path=\"a.txt\">
a &amp; b
</file>
<file path=\"z.txt\">
z &lt; 10
</file>
</files>
</repository>
";
        assert_eq!(xml_str, expected_xml);

        let empty_cases = [
            FileRecord {
                path: "empty.txt",
                content: "",
            },
            FileRecord {
                path: "newline.txt",
                content: "\n",
            },
        ];
        let empty_xml =
            render_digest_str(DigestFormat::Xml, "repo", None, &empty_cases, 0).unwrap();
        let expected_empty_xml = "\
<repository name=\"repo\">
<directory_structure>
├── empty.txt
└── newline.txt
</directory_structure>
<files>
<file path=\"empty.txt\">
</file>
<file path=\"newline.txt\">

</file>
</files>
</repository>
";
        assert_eq!(empty_xml, expected_empty_xml);

        let empty_text =
            render_digest_str(DigestFormat::Text, "repo", None, &empty_cases, 0).unwrap();
        let expected_empty_text = "\
Repository: repo
Files: 2
Skipped: 0

Directory structure:
├── empty.txt
└── newline.txt

Files:

==================================================
FILE: empty.txt
==================================================

==================================================
FILE: newline.txt
==================================================



";
        assert_eq!(empty_text, expected_empty_text);
    }

    #[test]
    fn renders_ascii_tree_correctly() {
        let cases: &[(&[&str], &str)] = &[
            (
                &["Cargo.toml", "src/core/a.rs", "src/lib.rs"],
                "\
├── Cargo.toml
└── src/
    ├── core/
    │   └── a.rs
    └── lib.rs
",
            ),
            (
                &["a/x.txt", "a/y.txt", "b/z.txt"],
                "\
├── a/
│   ├── x.txt
│   └── y.txt
└── b/
    └── z.txt
",
            ),
            (
                &["a/b/c/d/e.txt", "a/b/c/f.txt", "a/b/g.txt", "root.txt"],
                "\
├── a/
│   └── b/
│       ├── c/
│       │   ├── d/
│       │   │   └── e.txt
│       │   └── f.txt
│       └── g.txt
└── root.txt
",
            ),
        ];

        for &(paths, expected) in cases {
            let records: Vec<_> = paths
                .iter()
                .map(|&path| FileRecord { path, content: "" })
                .collect();
            let collection = collection_with_subpath("repo", None, None, &records, 0).unwrap();
            let mut buf = Vec::new();
            let mut out = BoundedSink::new(MAX_OUTPUT_SIZE, |chunk| {
                buf.extend_from_slice(chunk);
                Ok::<(), Infallible>(())
            });
            render_tree(&mut out, &collection, &[Escape::Pass; 256])
                .ok()
                .unwrap();
            assert_eq!(std::str::from_utf8(&buf).unwrap(), expected);
        }
    }

    #[test]
    fn component_at_offset_slices_correctly_and_handles_boundaries() {
        let path = "alpha/beta/gamma.rs";
        assert_eq!(component_at_offset(path, 0), ("alpha", true));
        assert_eq!(component_at_offset(path, 6), ("beta", true));
        assert_eq!(component_at_offset(path, 11), ("gamma.rs", false));

        let single = "root_file.txt";
        assert_eq!(component_at_offset(single, 0), ("root_file.txt", false));
    }

    #[test]
    #[should_panic(expected = "NormalizedPath extends past every tree offset")]
    fn component_at_offset_panics_when_offset_ends_the_path() {
        let _ = component_at_offset("root_file.txt", 13);
    }

    #[test]
    #[should_panic(expected = "out of bounds")]
    fn component_at_offset_panics_when_offset_passes_the_path() {
        let _ = component_at_offset("root_file.txt", 100);
    }

    #[test]
    fn token_counter_is_invariant_across_chunk_splits() {
        let sample = "Hello 안녕하세요! 1234\n🦀rust".as_bytes();
        let expected = estimate_tokens(sample);
        for split in 0..=sample.len() {
            let counter = TokenCounter::default()
                .push(&sample[..split])
                .push(&sample[split..]);
            assert_eq!(counter.finish(), expected, "split {split}");
        }
        let empty = TokenCounter::default().push(b"").push(b"");
        assert_eq!(empty.finish(), 0);
    }

    #[test]
    fn collection_with_propagates_sink_errors_and_checks_limit_before_sink() {
        let files = [FileRecord {
            path: "a.txt",
            content: "hello",
        }];
        let collection = collection_with_subpath("repo", None, None, &files, 0).unwrap();

        let err = collection_with(&collection, DigestFormat::Text, MAX_OUTPUT_SIZE, |_| {
            Err("disk full")
        });
        assert!(matches!(err, Err(RenderError::Sink("disk full"))));

        let mut received = 0usize;
        let overflow = collection_with(
            &collection,
            DigestFormat::Text,
            collection.total_bytes() as u64,
            |chunk| {
                received += chunk.len();
                Ok::<(), Infallible>(())
            },
        );
        assert!(matches!(
            overflow,
            Err(RenderError::Domain(DomainError::OutputTooLarge(_)))
        ));
        assert!(received <= collection.total_bytes());
    }
}
