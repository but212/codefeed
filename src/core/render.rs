//! Digest rendering (text and XML), token estimation, and output size cap enforcement.

use std::ops::Range;

use crate::core::config::DigestFormat;
use crate::core::error::DomainError;
use crate::core::policy::ASCII_BYTES_PER_TOKEN;
use crate::core::selector::{Collection, SortedFiles, output_too_large_error};

/// Rendered digest: the bytes to deliver and their token estimate.
#[derive(Debug)]
#[must_use]
pub(crate) struct RenderedDigest {
    pub(crate) bytes: Vec<u8>,
    pub(crate) estimated_tokens: usize,
}

/// Token estimation heuristic calculating ASCII bytes and non-ASCII character counts.
#[must_use]
fn estimate_tokens(bytes: &[u8]) -> usize {
    if bytes.is_empty() {
        return 0;
    }
    let (ascii_bytes, non_ascii_chars) =
        bytes
            .iter()
            .fold((0usize, 0usize), |(ascii, non_ascii), &b| {
                if b < 0x80 {
                    (ascii + 1, non_ascii)
                } else if b >= 0xC0 {
                    (ascii, non_ascii + 1)
                } else {
                    (ascii, non_ascii)
                }
            });

    let ascii_tokens = ascii_bytes / ASCII_BYTES_PER_TOKEN;
    let total = ascii_tokens + non_ascii_chars;
    total.max(1)
}

/// In-memory buffer with value-passing operations, bounded by `limit`.
///
/// `bytes.len() <= limit` holds because `push_bytes` is the only growth path.
#[derive(Debug)]
#[must_use]
struct BoundedBuffer {
    bytes: Vec<u8>,
    limit: u64,
}

impl BoundedBuffer {
    fn with_capacity(capacity: usize, limit: u64) -> Self {
        Self {
            bytes: Vec::with_capacity(capacity),
            limit,
        }
    }

    fn push_bytes(mut self, slice: &[u8]) -> Option<Self> {
        let remaining = self.limit.saturating_sub(self.bytes.len() as u64);
        if (slice.len() as u64) > remaining {
            return None;
        }
        self.bytes.extend_from_slice(slice);
        Some(self)
    }

    fn push_str(self, s: &str) -> Option<Self> {
        self.push_bytes(s.as_bytes())
    }

    fn finish(self) -> RenderedDigest {
        let estimated_tokens = estimate_tokens(&self.bytes);
        RenderedDigest {
            bytes: self.bytes,
            estimated_tokens,
        }
    }
}

/// Renders collected files into [`RenderedDigest`], enforcing `max_output_size` and estimating tokens.
///
/// # Output Size Invariant
///
/// 1. `Selector::push_file` checks raw arena bytes against `max_output_size` early.
/// 2. [`BoundedBuffer`] enforces `max_output_size` during rendering.
///
/// Soundness requires `rendered_bytes >= raw_bytes` (`files.total_bytes()`): text adds framing/headers/tree,
/// and XML escapes or sanitizes bytes without shrinking length.
///
/// # Errors
///
/// Returns [`DomainError::OutputTooLarge`] if output exceeds `max_output_size`.
pub(crate) fn collection(
    collection: &Collection,
    format: DigestFormat,
    max_output_size: u64,
) -> Result<RenderedDigest, DomainError> {
    let extra = match format {
        DigestFormat::Text => collection.files.len() * 128 + 4096,
        DigestFormat::Xml => {
            collection.files.total_bytes() / 16 + collection.files.len() * 64 + 4096
        }
    };
    let max_capacity = usize::try_from(max_output_size).unwrap_or(usize::MAX);
    let capacity = collection
        .files
        .total_bytes()
        .saturating_add(extra)
        .min(max_capacity);
    let buf = BoundedBuffer::with_capacity(capacity, max_output_size);
    render_digest(buf, collection, format)
        .map(BoundedBuffer::finish)
        .ok_or_else(|| output_too_large_error(max_output_size, collection.files.iter()))
}

const REPO_PREFIX: &str = "Repository: ";
const REVISION_PREFIX: &str = "Revision: ";
const SUBPATH_PREFIX: &str = "Subpath: ";
const FILES_PREFIX: &str = "Files: ";
const SKIPPED_PREFIX: &str = "\nSkipped: ";
const DIR_HEADER: &str = "Directory structure:\n";
const FILES_HEADER: &str = "\nFiles:\n\n";
const FILE_BLOCK_PREFIX: &str = "==================================================\nFILE: ";
const FILE_BLOCK_SUFFIX: &str = "\n==================================================\n\n";
const NEWLINE: &str = "\n";
const METADATA_SUFFIX: &str = "\n\n";

const XML_REPO_START: &str = "<repository name=\"";
const XML_REVISION_ATTR: &str = "\" revision=\"";
const XML_SUBPATH_ATTR: &str = "\" subpath=\"";
const XML_TAG_CLOSE: &str = "\">\n";
const XML_DIR_START: &str = "<directory_structure>\n";
const XML_DIR_END: &str = "</directory_structure>\n";
const XML_FILES_START: &str = "<files>\n";
const XML_FILES_END: &str = "</files>\n";
const XML_REPO_END: &str = "</repository>\n";
const XML_FILE_START: &str = "<file path=\"";
const XML_FILE_END: &str = "</file>\n";

fn render_files(
    mut buf: BoundedBuffer,
    files: &SortedFiles,
    format: DigestFormat,
) -> Option<BoundedBuffer> {
    match format {
        DigestFormat::Text => {
            for file in files.iter() {
                buf = buf.push_str(FILE_BLOCK_PREFIX)?;
                buf = write_escaped(buf, file.path, &HEADER_ESCAPE)?;
                buf = buf.push_str(FILE_BLOCK_SUFFIX)?;
                if !file.content.is_empty() {
                    buf = buf.push_bytes(file.content.as_bytes())?;
                    if !file.content.ends_with('\n') {
                        buf = buf.push_str(NEWLINE)?;
                    }
                    buf = buf.push_str(NEWLINE)?;
                }
            }
        }
        DigestFormat::Xml => {
            for file in files.iter() {
                buf = buf.push_str(XML_FILE_START)?;
                buf = write_escaped(buf, file.path, &XML_SINGLE_LINE_ESCAPE)?;
                buf = buf.push_str(XML_TAG_CLOSE)?;
                if !file.content.is_empty() {
                    buf = write_escaped(buf, file.content, &XML_BODY_ESCAPE)?;
                    if !file.content.ends_with('\n') {
                        buf = buf.push_str(NEWLINE)?;
                    }
                }
                buf = buf.push_str(XML_FILE_END)?;
            }
        }
    }
    Some(buf)
}

fn render_digest(
    mut buf: BoundedBuffer,
    collection: &Collection,
    format: DigestFormat,
) -> Option<BoundedBuffer> {
    let subpath = collection.subpath.as_deref();
    match format {
        DigestFormat::Text => {
            buf = buf.push_str(REPO_PREFIX)?;
            buf = write_escaped(buf, &collection.label, &HEADER_ESCAPE)?;
            buf = buf.push_str(NEWLINE)?;
            for (prefix, value) in [
                (REVISION_PREFIX, collection.revision.as_deref()),
                (SUBPATH_PREFIX, subpath),
            ] {
                if let Some(val) = value {
                    buf = buf.push_str(prefix)?;
                    buf = write_escaped(buf, val, &HEADER_ESCAPE)?;
                    buf = buf.push_str(NEWLINE)?;
                }
            }
            buf = buf.push_str(FILES_PREFIX)?;
            buf = buf.push_str(&collection.files.len().to_string())?;
            buf = buf.push_str(SKIPPED_PREFIX)?;
            buf = buf.push_str(&collection.skipped.to_string())?;
            buf = buf.push_str(METADATA_SUFFIX)?;
            buf = buf.push_str(DIR_HEADER)?;
            buf = render_tree(buf, &collection.files, &HEADER_ESCAPE)?;
            buf = buf.push_str(FILES_HEADER)?;
            render_files(buf, &collection.files, DigestFormat::Text)
        }
        DigestFormat::Xml => {
            buf = buf.push_str(XML_REPO_START)?;
            buf = write_escaped(buf, &collection.label, &XML_SINGLE_LINE_ESCAPE)?;
            for (attr, value) in [
                (XML_REVISION_ATTR, collection.revision.as_deref()),
                (XML_SUBPATH_ATTR, subpath),
            ] {
                if let Some(val) = value {
                    buf = buf.push_str(attr)?;
                    buf = write_escaped(buf, val, &XML_SINGLE_LINE_ESCAPE)?;
                }
            }
            buf = buf.push_str(XML_TAG_CLOSE)?;
            buf = buf.push_str(XML_DIR_START)?;
            buf = render_tree(buf, &collection.files, &XML_SINGLE_LINE_ESCAPE)?;
            buf = buf.push_str(XML_DIR_END)?;
            buf = buf.push_str(XML_FILES_START)?;
            buf = render_files(buf, &collection.files, DigestFormat::Xml)?;
            buf = buf.push_str(XML_FILES_END)?;
            buf.push_str(XML_REPO_END)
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
    Apos,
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
            Self::Apos => "&apos;",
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
        b'"' => Escape::Quot,
        b'&' => Escape::Amp,
        b'\'' => Escape::Apos,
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
    while i < bytes.len() && (escape_table[bytes[i] as usize] as u8) == 0 {
        i += 1;
    }
    i
}
fn write_escaped(
    mut buf: BoundedBuffer,
    value: &str,
    escape_table: &[Escape; 256],
) -> Option<BoundedBuffer> {
    let bytes = value.as_bytes();
    let mut last = 0;
    let mut i = 0;
    while i < bytes.len() {
        i = find_special(bytes, i, escape_table);
        if i == bytes.len() {
            break;
        }
        let tag = escape_table[bytes[i] as usize];
        if tag == Escape::NoncharacterLead {
            if let Some(&[0xBF, 0xBE | 0xBF]) = bytes.get(i + 1..i + 3) {
                buf = buf.push_bytes(&bytes[last..i])?;
                buf = buf.push_str("\u{FFFD}")?;
                i += 3;
                last = i;
            } else {
                i += 1;
            }
        } else {
            buf = buf.push_bytes(&bytes[last..i])?;
            buf = buf.push_str(tag.replacement())?;
            i += 1;
            last = i;
        }
    }
    buf.push_bytes(&bytes[last..])
}

const TREE_BRANCH: &str = "├── ";
const TREE_LAST: &str = "└── ";
const TREE_VERTICAL: &str = "│   ";
const TREE_SPACE: &str = "    ";

/// Renders the tree of pre-sorted files using the caller's escape lookup table.
fn render_tree(
    buf: BoundedBuffer,
    files: &SortedFiles,
    escape_table: &[Escape; 256],
) -> Option<BoundedBuffer> {
    render_level(buf, files, 0..files.len(), 0, String::new(), escape_table).map(|(buf, _)| buf)
}

fn render_level(
    mut buf: BoundedBuffer,
    files: &SortedFiles,
    range: Range<usize>,
    offset: usize,
    mut prefix: String,
    escape_table: &[Escape; 256],
) -> Option<(BoundedBuffer, String)> {
    let mut i = range.start;
    while i < range.end {
        let first_path = files.path_at(i);
        let (name, is_dir) = component_at_offset(first_path, offset);
        let start = i;
        i += 1;
        if is_dir {
            // Paths in this range already share the prefix before `offset`.
            let dir_prefix = &first_path[offset..=(offset + name.len())];
            while i < range.end && files.path_at(i)[offset..].starts_with(dir_prefix) {
                i += 1;
            }
        }
        let end = i;
        let is_last = end == range.end;

        buf = buf.push_str(&prefix)?;
        buf = buf.push_str(if is_last { TREE_LAST } else { TREE_BRANCH })?;
        buf = write_escaped(buf, name, escape_table)?;

        if is_dir {
            buf = buf.push_bytes(b"/\n")?;
            let saved_len = prefix.len();
            prefix.push_str(if is_last { TREE_SPACE } else { TREE_VERTICAL });
            (buf, prefix) = render_level(
                buf,
                files,
                start..end,
                offset + name.len() + 1,
                prefix,
                escape_table,
            )?;
            prefix.truncate(saved_len);
        } else {
            buf = buf.push_bytes(b"\n")?;
        }
    }

    Some((buf, prefix))
}

/// Returns the path component at `offset` and whether `/` follows it.
///
/// # Panics
///
/// Panics if `offset` is off a char boundary or empty; unreachable for [`SortedFiles`] (`NormalizedPath`, I-01).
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

    use crate::core::error::ErrorDetail;
    use crate::core::normalized_path;
    use crate::core::path::Subpath;
    use crate::core::policy::{
        ASCII_BYTES_PER_TOKEN, Limits, MAX_FILE_SIZE_USIZE, MAX_OUTPUT_SIZE, MAX_OUTPUT_SIZE_USIZE,
    };
    use crate::core::selector::{FileRecord, Selector};

    fn collection_from(
        label: &str,
        revision: Option<&str>,
        files: &[FileRecord<'_>],
        skipped: usize,
    ) -> Result<Collection, DomainError> {
        let mut selector = Selector::with_limits(Limits::default());
        for file in files {
            selector = selector
                .admit_file(normalized_path(file.path))?
                .settle(Some(file.content.as_bytes()))?;
        }
        let mut collection =
            selector.finish(label.to_string(), revision.map(str::to_string), None)?;
        collection.skipped = skipped;
        Ok(collection)
    }

    #[test]
    fn render_fails_at_every_write_position_within_its_limit() -> Result<(), DomainError> {
        // Every write (framing, header, tree, escaped body) must propagate a limit failure.
        let collection = collection_from(
            "repo",
            Some("abc123"),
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
                let buf = BoundedBuffer {
                    limit,
                    ..BoundedBuffer::with_capacity(0, MAX_OUTPUT_SIZE)
                };
                render_digest(buf, &collection, format)
            };
            let full = render_at(u64::MAX)
                .expect("unlimited render succeeds")
                .finish()
                .bytes;
            assert!(
                full.len() >= collection.files.total_bytes(),
                "{format:?}: rendered length ({}) < raw bytes ({})",
                full.len(),
                collection.files.total_bytes()
            );
            for limit in 0..full.len() as u64 {
                assert!(render_at(limit).is_none(), "{format:?} limit {limit}");
            }
            let exact = render_at(full.len() as u64).expect("exact limit succeeds");
            assert_eq!(exact.finish().bytes, full, "{format:?}");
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
                .admit_file(normalized_path(&name))?
                .settle(Some(chunk.as_bytes()))?;
        }
        let tail_name = "large.txt";
        let tail_content = "x".repeat(remaining - tail_name.len());
        selector = selector
            .admit_file(normalized_path(tail_name))?
            .settle(Some(tail_content.as_bytes()))?;
        let collection = selector.finish("repo".into(), None, None)?;
        match super::collection(&collection, DigestFormat::Text, MAX_OUTPUT_SIZE) {
            Err(DomainError::OutputTooLarge(err)) => {
                assert_ne!(err.largest, [] as [(ErrorDetail, usize); 0]);
            }
            other => panic!("expected OutputTooLarge, got {other:?}"),
        }
        Ok(())
    }

    #[test]
    fn format_escaping_and_control_character_policy() -> Result<(), Box<dyn std::error::Error>> {
        let raw_ansi = "\x1b[31mRed Alert\x1b[0m\tTabbed\r\nNewline";
        let collection = collection_from(
            "repo",
            None,
            &[FileRecord {
                path: "ansi.txt",
                content: raw_ansi,
            }],
            0,
        )?;

        let text_digest = super::collection(&collection, DigestFormat::Text, MAX_OUTPUT_SIZE)?;
        let text_rendered = std::str::from_utf8(&text_digest.bytes)?;
        assert!(
            text_rendered.contains(raw_ansi),
            "Text format must preserve raw ANSI/control characters for LLM fidelity"
        );

        let xml_digest = super::collection(&collection, DigestFormat::Xml, MAX_OUTPUT_SIZE)?;
        let xml_str = std::str::from_utf8(&xml_digest.bytes)?;
        assert!(
            !xml_str.contains('\x1b'),
            "XML format must not emit raw ASCII ESC"
        );
        assert!(
            xml_str.contains("\u{FFFD}[31mRed Alert\u{FFFD}[0m\tTabbed\r\nNewline"),
            "XML format must sanitize ESC to replacement char while preserving valid whitespace"
        );

        let mut scoped_collection = collection;
        scoped_collection.subpath = Some(Subpath::new("crates/core").unwrap());
        let scoped_text = String::from_utf8(
            super::collection(&scoped_collection, DigestFormat::Text, MAX_OUTPUT_SIZE)?.bytes,
        )?;
        assert!(scoped_text.contains("Repository: repo\nSubpath: crates/core\n"));
        let scoped_xml = String::from_utf8(
            super::collection(&scoped_collection, DigestFormat::Xml, MAX_OUTPUT_SIZE)?.bytes,
        )?;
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
└── dir&#10;name&#13;&#9;\\back/
    └── file.rs
</directory_structure>
<files>
<file path=\"dir&#10;name&#13;&#9;\\back/file.rs\">
fn main() {\n\tprintln!(&quot;hello&quot;);\r\n}
</file>
</files>
</repository>
";
        assert_eq!(xml_attr_str, expected_xml_attr);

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
        let buf = write_escaped(
            BoundedBuffer::with_capacity(0, MAX_OUTPUT_SIZE),
            value,
            escape_table,
        )
        .unwrap();
        String::from_utf8(buf.finish().bytes).unwrap()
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
                "&lt;tag attr=&quot;val&quot;&gt;&apos;hello&apos;&lt;/tag&gt;",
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
                "tab&#9;newline&#13;&#10;quote&quot;amp&amp;apos&apos;&lt;tag&gt;",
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
                '"' => "&quot;".into(),
                '&' => "&amp;".into(),
                '\'' => "&apos;".into(),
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

        fn escapers() -> [Escaper; 3] {
            [
                ("header", &HEADER_ESCAPE, model_header),
                ("xml body", &XML_BODY_ESCAPE, model_xml_body),
                (
                    "xml single line",
                    &XML_SINGLE_LINE_ESCAPE,
                    model_xml_single_line,
                ),
            ]
        }

        proptest! {
            #![proptest_config(crate::core::proptest_config())]

            /// Each escaper maps every character independently, as its documented table says.
            #[test]
            fn escaping_matches_the_per_character_table(value in text()) {
                for (name, escape_table, model) in escapers() {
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
                for (name, special_at, _) in escapers() {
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
        let collection = collection_from(label, revision, files, skipped).expect("valid fixture");
        let buf = render_digest(
            BoundedBuffer::with_capacity(0, MAX_OUTPUT_SIZE),
            &collection,
            format,
        )?;
        Some(String::from_utf8(buf.finish().bytes).unwrap())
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
        let collection = collection_from("my-repo", Some("v1.0"), &files, 2).unwrap();
        let buf = render_digest(
            BoundedBuffer::with_capacity(0, MAX_OUTPUT_SIZE),
            &collection,
            DigestFormat::Text,
        )
        .unwrap();
        let digest = buf.finish();
        assert_eq!(digest.estimated_tokens, estimate_tokens(&digest.bytes));
        let streamed_str = std::str::from_utf8(&digest.bytes).unwrap();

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
            let collection = collection_from("repo", None, &records, 0).unwrap();
            let buf = render_tree(
                BoundedBuffer::with_capacity(0, MAX_OUTPUT_SIZE),
                &collection.files,
                &[Escape::Pass; 256],
            )
            .unwrap();
            let digest = buf.finish();
            assert_eq!(std::str::from_utf8(&digest.bytes).unwrap(), expected);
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
}
