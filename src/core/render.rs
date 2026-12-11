//! Digest rendering (text and XML), token estimation, and output size cap enforcement.

use std::ops::Range;

use crate::core::error::{DomainError, ErrorDetail};
use crate::core::policy::{ASCII_BYTES_PER_TOKEN, MAX_OUTPUT_SIZE, MAX_OUTPUT_SIZE_USIZE};
use crate::core::selector::{CollectionResult, SortedFiles};
use crate::core::source::{DigestFormat, IngestReport, OutputTarget};

/// Rendered digest: the bytes to deliver and their token estimate.
#[derive(Debug)]
#[must_use]
pub(crate) struct RenderedDigest {
    pub(crate) bytes: Vec<u8>,
    pub(crate) estimated_tokens: usize,
}

/// Token estimation heuristic calculating ASCII bytes and non-ASCII character counts.
#[must_use]
fn estimate_tokens_from_bytes(bytes: &[u8]) -> usize {
    if bytes.is_empty() {
        return 0;
    }
    let ascii_bytes = bytes.iter().filter(|&&b| b < 0x80).count();
    let non_ascii_chars = bytes.iter().filter(|&&b| b >= 0xC0).count();

    let ascii_tokens = ascii_bytes / ASCII_BYTES_PER_TOKEN;
    let total = ascii_tokens + non_ascii_chars;
    total.max(1)
}

/// Error returned when rendered content exceeds the buffer's limit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct OutputLimitExceeded;

/// In-memory buffer with value-passing operations, bounded by `limit`.
///
/// `bytes.len() <= limit` holds because `push_bytes` is the only growth path. Outside `cfg(test)`,
/// [`BoundedBuffer::with_capacity`] is the sole constructor and fixes `limit` to [`MAX_OUTPUT_SIZE`](crate::core::policy::MAX_OUTPUT_SIZE).
#[derive(Debug)]
#[cfg_attr(test, derive(PartialEq, Eq))]
#[must_use]
struct BoundedBuffer {
    bytes: Vec<u8>,
    limit: u64,
}

#[cfg(test)]
impl Default for BoundedBuffer {
    fn default() -> Self {
        Self::with_capacity(0)
    }
}

impl BoundedBuffer {
    fn with_capacity(capacity: usize) -> Self {
        Self {
            bytes: Vec::with_capacity(capacity),
            limit: MAX_OUTPUT_SIZE,
        }
    }

    #[cfg(test)]
    fn with_limit(capacity: usize, limit: u64) -> Self {
        Self {
            limit,
            ..Self::with_capacity(capacity)
        }
    }

    fn push_bytes(mut self, slice: &[u8]) -> Result<Self, OutputLimitExceeded> {
        let new_len = self.bytes.len() + slice.len();
        if new_len as u64 > self.limit {
            return Err(OutputLimitExceeded);
        }
        self.bytes.extend_from_slice(slice);
        Ok(self)
    }

    fn push_str(self, s: &str) -> Result<Self, OutputLimitExceeded> {
        self.push_bytes(s.as_bytes())
    }

    fn finish(self) -> RenderedDigest {
        let estimated_tokens = estimate_tokens_from_bytes(&self.bytes);
        RenderedDigest {
            bytes: self.bytes,
            estimated_tokens,
        }
    }
}

impl CollectionResult {
    /// Renders collected files into [`RenderedDigest`], enforcing [`MAX_OUTPUT_SIZE`](crate::core::policy::MAX_OUTPUT_SIZE) and estimating tokens.
    ///
    /// # Output Size Invariant
    ///
    /// 1. `FileStorage::push` checks raw arena bytes against `MAX_OUTPUT_SIZE` early.
    /// 2. [`BoundedBuffer`] enforces `MAX_OUTPUT_SIZE` during rendering.
    ///
    /// Soundness requires `rendered_bytes >= raw_bytes` (`files.total_bytes()`): text adds framing/headers/tree,
    /// and XML escapes or sanitizes bytes without shrinking length.
    ///
    /// # Errors
    ///
    /// Returns [`DomainError::OutputTooLarge`] if output exceeds `MAX_OUTPUT_SIZE`.
    pub(crate) fn render(&self, format: DigestFormat) -> Result<RenderedDigest, DomainError> {
        let extra = match format {
            DigestFormat::Text => self.files.len() * 128 + 4096,
            DigestFormat::Xml => self.files.total_bytes() / 16 + self.files.len() * 64 + 4096,
        };
        let capacity = self
            .files
            .total_bytes()
            .saturating_add(extra)
            .min(MAX_OUTPUT_SIZE_USIZE);
        let buf = BoundedBuffer::with_capacity(capacity);
        match render_digest(buf, self, format) {
            Ok(buf) => Ok(buf.finish()),
            Err(OutputLimitExceeded) => Err(self.files.output_too_large_error()),
        }
    }
}

const REPOSITORY_PREFIX: &str = "Repository: ";
const REVISION_PREFIX: &str = "Revision: ";
const FILES_PREFIX: &str = "Files: ";
const SKIPPED_PREFIX: &str = "\nSkipped: ";
const DIRECTORY_HEADER: &str = "Directory structure:\n";
const FILES_HEADER: &str = "\nFiles:\n\n";
const FILE_BLOCK_PREFIX: &str = "==================================================\nFILE: ";
const FILE_BLOCK_SUFFIX: &str = "\n==================================================\n\n";
const NEWLINE: &str = "\n";
const METADATA_SUFFIX: &str = "\n\n";

const XML_REPO_START: &str = "<repository name=\"";
const XML_REVISION_ATTR: &str = "\" revision=\"";
const XML_TAG_CLOSE: &str = "\">\n";
const XML_DIR_START: &str = "<directory_structure>\n";
const XML_DIR_END: &str = "</directory_structure>\n";
const XML_FILES_START: &str = "<files>\n";
const XML_FILES_END: &str = "</files>\n";
const XML_REPO_END: &str = "</repository>\n";
const XML_FILE_START: &str = "<file path=\"";

fn render_digest(
    mut buf: BoundedBuffer,
    collection: &CollectionResult,
    format: DigestFormat,
) -> Result<BoundedBuffer, OutputLimitExceeded> {
    match format {
        DigestFormat::Text => {
            buf = buf.push_str(REPOSITORY_PREFIX)?;
            buf = write_escaped(buf, &collection.label, &HEADER_ESCAPE)?;
            buf = buf.push_str(NEWLINE)?;
            if let Some(rev) = collection.revision.as_deref() {
                buf = buf.push_str(REVISION_PREFIX)?;
                buf = write_escaped(buf, rev, &HEADER_ESCAPE)?;
                buf = buf.push_str(NEWLINE)?;
            }
            buf = buf.push_str(FILES_PREFIX)?;
            buf = buf.push_str(&collection.files.len().to_string())?;
            buf = buf.push_str(SKIPPED_PREFIX)?;
            buf = buf.push_str(&collection.skipped.to_string())?;
            buf = buf.push_str(METADATA_SUFFIX)?;
            buf = buf.push_str(DIRECTORY_HEADER)?;
            buf = render_tree(buf, &collection.files, &HEADER_ESCAPE)?;
            buf = buf.push_str(FILES_HEADER)?;
            for file in collection.files.iter() {
                buf = buf.push_str(FILE_BLOCK_PREFIX)?;
                buf = write_escaped(buf, file.path, &HEADER_ESCAPE)?;
                buf = buf.push_str(FILE_BLOCK_SUFFIX)?;
                if !file.content.is_empty() {
                    buf = buf.push_bytes(file.content.as_bytes())?;
                    let tail: &[u8] = if file.content.ends_with('\n') {
                        b"\n"
                    } else {
                        b"\n\n"
                    };
                    buf = buf.push_bytes(tail)?;
                }
            }
            Ok(buf)
        }
        DigestFormat::Xml => {
            buf = buf.push_str(XML_REPO_START)?;
            buf = write_escaped(buf, &collection.label, &XML_SINGLE_LINE_ESCAPE)?;
            if let Some(rev) = collection.revision.as_deref() {
                buf = buf.push_str(XML_REVISION_ATTR)?;
                buf = write_escaped(buf, rev, &XML_SINGLE_LINE_ESCAPE)?;
            }
            buf = buf.push_str(XML_TAG_CLOSE)?;
            buf = buf.push_str(XML_DIR_START)?;
            buf = render_tree(buf, &collection.files, &XML_SINGLE_LINE_ESCAPE)?;
            buf = buf.push_str(XML_DIR_END)?;
            buf = buf.push_str(XML_FILES_START)?;
            for file in collection.files.iter() {
                buf = buf.push_str(XML_FILE_START)?;
                buf = write_escaped(buf, file.path, &XML_SINGLE_LINE_ESCAPE)?;
                buf = buf.push_str(XML_TAG_CLOSE)?;
                let needs_newline = if file.content.is_empty() {
                    false
                } else {
                    buf = write_escaped(buf, file.content, &XML_BODY_ESCAPE)?;
                    !file.content.ends_with('\n')
                };
                let tail = if needs_newline {
                    "\n</file>\n"
                } else {
                    "</file>\n"
                };
                buf = buf.push_str(tail)?;
            }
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
    NoncharLead,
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
            Self::Pass | Self::NoncharLead => "",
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
        0..=8 | 11 | 12 | 14..=31 => Escape::Replacement,
        b'"' => Escape::Quot,
        b'&' => Escape::Amp,
        b'\'' => Escape::Apos,
        b'<' => Escape::Lt,
        b'>' => Escape::Gt,
        0xEF => Escape::NoncharLead,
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
        let mut lut = [Escape::Pass; 256];
        let mut b = 0usize;
        while b < 256 {
            #[expect(
                clippy::cast_possible_truncation,
                reason = "loop index b is bounded to 0..256"
            )]
            {
                lut[b] = $fn(b as u8);
            }
            b += 1;
        }
        lut
    }};
}

const HEADER_ESCAPE: [Escape; 256] = escape_table!(header_tag);
const XML_BODY_ESCAPE: [Escape; 256] = escape_table!(xml_body_tag);
const XML_SINGLE_LINE_ESCAPE: [Escape; 256] = escape_table!(xml_single_line_tag);

fn find_special(bytes: &[u8], mut i: usize, lut: &[Escape; 256]) -> usize {
    while let Some(chunk) = bytes.get(i..i + 8) {
        let mask = chunk
            .iter()
            .fold(0u8, |acc, &b| acc | (lut[b as usize] as u8));
        if mask != 0 {
            break;
        }
        i += 8;
    }
    while i < bytes.len() && (lut[bytes[i] as usize] as u8) == 0 {
        i += 1;
    }
    i
}
fn write_escaped(
    mut buf: BoundedBuffer,
    value: &str,
    lut: &[Escape; 256],
) -> Result<BoundedBuffer, OutputLimitExceeded> {
    let bytes = value.as_bytes();
    let mut last = 0;
    let mut i = 0;
    while i < bytes.len() {
        i = find_special(bytes, i, lut);
        if i == bytes.len() {
            break;
        }
        let tag = lut[bytes[i] as usize];
        if tag == Escape::NoncharLead {
            if i + 2 < bytes.len()
                && bytes[i + 1] == 0xBF
                && (bytes[i + 2] == 0xBE || bytes[i + 2] == 0xBF)
            {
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
const TREE_VERT: &str = "│   ";
const TREE_SPACE: &str = "    ";

/// Renders the tree of pre-sorted files using the caller's escape lookup table.
fn render_tree(
    buf: BoundedBuffer,
    files: &SortedFiles,
    lut: &[Escape; 256],
) -> Result<BoundedBuffer, OutputLimitExceeded> {
    render_level(buf, files, 0..files.len(), 0, String::new(), lut).map(|(buf, _)| buf)
}

fn render_level(
    mut buf: BoundedBuffer,
    files: &SortedFiles,
    range: Range<usize>,
    offset: usize,
    mut prefix: String,
    lut: &[Escape; 256],
) -> Result<(BoundedBuffer, String), OutputLimitExceeded> {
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
        buf = write_escaped(buf, name, lut)?;

        if is_dir {
            buf = buf.push_bytes(b"/\n")?;
            let saved_len = prefix.len();
            prefix.push_str(if is_last { TREE_SPACE } else { TREE_VERT });
            (buf, prefix) =
                render_level(buf, files, start..end, offset + name.len() + 1, prefix, lut)?;
            prefix.truncate(saved_len);
        } else {
            buf = buf.push_bytes(b"\n")?;
        }
    }

    Ok((buf, prefix))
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

/// One-line summary of a finished run, naming where the digest went.
#[must_use]
pub(crate) fn completion_message(report: &IngestReport) -> String {
    let included = report.included_files;
    let skipped = report.skipped_files;
    let tokens = report.estimated_tokens;
    let destination = match &report.output {
        OutputTarget::File(path) => ErrorDetail::new(path.to_string_lossy()).into_inner(),
        OutputTarget::Stdout => "to stdout".to_string(),
    };
    format!("Wrote {destination} ({included} files, {skipped} skipped, ~{tokens} tokens)")
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::path::PathBuf;

    use crate::core::selector::FileRecord;

    #[test]
    fn completion_message_names_destination() {
        // The summary line is a README contract. The destination is echoed to the terminal,
        // so control characters in it must not reach the output.
        let cases = [
            (
                OutputTarget::File(PathBuf::from("digest.txt")),
                10,
                2,
                1500,
                "Wrote digest.txt (10 files, 2 skipped, ~1500 tokens)",
            ),
            (
                OutputTarget::Stdout,
                5,
                0,
                300,
                "Wrote to stdout (5 files, 0 skipped, ~300 tokens)",
            ),
            (
                OutputTarget::File(PathBuf::from("a\x1b[2J\nb.txt")),
                1,
                0,
                1,
                "Wrote a\u{FFFD}[2J b.txt (1 files, 0 skipped, ~1 tokens)",
            ),
        ];
        for (output, included_files, skipped_files, estimated_tokens, expected) in cases {
            let report = IngestReport {
                output,
                included_files,
                skipped_files,
                estimated_tokens,
            };
            assert_eq!(completion_message(&report), expected);
        }
    }

    #[test]
    fn rendered_size_is_at_least_raw_stored_bytes() -> Result<(), Box<dyn std::error::Error>> {
        let test_cases = [
            ("empty", vec![]),
            (
                "single_plain",
                vec![FileRecord {
                    path: "main.rs",
                    content: "fn main() {}",
                }],
            ),
            (
                "xml_special",
                vec![FileRecord {
                    path: "sub/test.xml",
                    content: "a & b < c > d \"quote\" 'single'",
                }],
            ),
            (
                "control_chars",
                vec![FileRecord {
                    path: "ctrl.txt",
                    content: "\x00\x01\x08\x0B\x0C\x0E\x1F",
                }],
            ),
        ];

        for (label, records) in test_cases {
            let files = SortedFiles::from_file_records(records)
                .expect("test fixture has no file/directory collision");
            let raw_bytes = files.total_bytes();

            let collection = CollectionResult {
                label: label.to_string(),
                revision: None,
                files,
                skipped: 0,
            };

            for format in [DigestFormat::Text, DigestFormat::Xml] {
                let digest = collection.render(format)?;
                assert!(
                    digest.bytes.len() >= raw_bytes,
                    "Format {format:?} output length ({}) must be >= raw arena bytes ({raw_bytes}) for {label}",
                    digest.bytes.len()
                );
            }
        }
        Ok(())
    }

    #[test]
    fn render_fails_at_every_write_position_within_its_limit() -> Result<(), DomainError> {
        // Every write (framing, header, tree, escaped body) must propagate a limit failure.
        let files = SortedFiles::from_file_records([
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
        ])?;
        let collection = CollectionResult {
            label: "repo".into(),
            revision: Some("abc123".into()),
            files,
            skipped: 1,
        };

        for format in [DigestFormat::Text, DigestFormat::Xml] {
            let render_at = |limit: u64| {
                render_digest(BoundedBuffer::with_limit(0, limit), &collection, format)
            };
            let full = render_at(u64::MAX)
                .expect("unlimited render succeeds")
                .finish()
                .bytes;
            for limit in 0..full.len() as u64 {
                assert_eq!(
                    render_at(limit).err(),
                    Some(OutputLimitExceeded),
                    "{format:?} limit {limit}"
                );
            }
            let exact = render_at(full.len() as u64).expect("exact limit succeeds");
            assert_eq!(exact.finish().bytes, full, "{format:?}");
        }
        Ok(())
    }

    #[test]
    fn render_enforces_output_size_cap() -> Result<(), DomainError> {
        // Raw bytes fill the storage cap exactly, so `push` accepts them and render framing exceeds it.
        let path = "large.txt";
        let content = "x".repeat(MAX_OUTPUT_SIZE_USIZE - path.len());
        let files = SortedFiles::from_file_records([FileRecord {
            path,
            content: content.as_str(),
        }])?;
        let collection = CollectionResult {
            label: "repo".into(),
            revision: None,
            files,
            skipped: 0,
        };
        match collection.render(DigestFormat::Text) {
            Err(DomainError::OutputTooLarge(err)) => {
                assert_eq!(err.largest.len(), 1);
                assert_eq!(&*err.largest[0].0, "large.txt");
            }
            other => panic!("expected OutputTooLarge, got {other:?}"),
        }
        Ok(())
    }

    #[test]
    fn control_character_policy_preserves_raw_text_and_sanitizes_xml()
    -> Result<(), Box<dyn std::error::Error>> {
        let raw_ansi = "\x1b[31mRed Alert\x1b[0m\tTabbed\r\nNewline";
        let files = [FileRecord {
            path: "ansi.txt",
            content: raw_ansi,
        }];

        let collection = CollectionResult {
            label: "repo".into(),
            revision: None,
            files: SortedFiles::from_file_records(files)
                .expect("test fixture has no file/directory collision"),
            skipped: 0,
        };

        let text_digest = collection.render(DigestFormat::Text)?;
        let text_rendered = std::str::from_utf8(&text_digest.bytes)?;
        assert!(
            text_rendered.contains(raw_ansi),
            "Text format must preserve raw ANSI/control characters for LLM fidelity"
        );

        let xml_digest = collection.render(DigestFormat::Xml)?;
        let xml_str = std::str::from_utf8(&xml_digest.bytes)?;
        assert!(
            !xml_str.contains('\x1b'),
            "XML format must not emit raw ASCII ESC"
        );
        assert!(
            xml_str.contains("\u{FFFD}[31mRed Alert\u{FFFD}[0m\tTabbed\r\nNewline"),
            "XML format must sanitize ESC to replacement char while preserving valid whitespace"
        );

        Ok(())
    }

    #[test]
    fn estimate_tokens_matches_reference_definition() {
        assert_eq!(estimate_tokens_from_bytes(b""), 0);
        assert_eq!(estimate_tokens_from_bytes(b"a"), 1);
        assert_eq!(estimate_tokens_from_bytes(b"abc"), 1);
        assert_eq!(estimate_tokens_from_bytes(b"abcd"), 1);
        assert_eq!(estimate_tokens_from_bytes(b"abcde"), 1);
        assert_eq!(estimate_tokens_from_bytes(b"abcdefgh"), 2);
        // Korean text "안녕하세요" (5 characters, 15 UTF-8 bytes) -> 5 tokens
        assert_eq!(estimate_tokens_from_bytes("안녕하세요".as_bytes()), 5);
        // "Hello 안녕하세요" -> 6 ASCII bytes (1 token) + 5 Korean chars (5 tokens) = 6 tokens
        assert_eq!(estimate_tokens_from_bytes("Hello 안녕하세요".as_bytes()), 6);

        // Reference: the heuristic from README.md (Output) with the ratio from src/core/policy/mod.rs, written as a single loop.
        fn reference(bytes: &[u8]) -> usize {
            if bytes.is_empty() {
                return 0;
            }
            let mut ascii = 0usize;
            let mut lead = 0usize;
            for &b in bytes {
                if b < 0x80 {
                    ascii += 1;
                }
                if b >= 0xC0 {
                    lead += 1;
                }
            }
            (ascii / ASCII_BYTES_PER_TOKEN + lead).max(1)
        }

        let lengths = [
            1, 2, 3, 4, 5, 7, 8, 9, 15, 16, 17, 31, 32, 33, 63, 64, 65, 254, 255, 256, 510, 511,
            512, 4095, 4096, 4097, 8191, 8192, 8193,
        ];
        for len in lengths {
            let cycled: Vec<u8> = (0..=255u8).cycle().take(len).collect();
            assert_eq!(
                estimate_tokens_from_bytes(&cycled),
                reference(&cycled),
                "cycled bytes, len {len}"
            );
        }
        for value in 0..=255u8 {
            for len in [1, 2, 3, 4, 5, 64, 4097] {
                let uniform = vec![value; len];
                assert_eq!(
                    estimate_tokens_from_bytes(&uniform),
                    reference(&uniform),
                    "byte {value:#04x}, len {len}"
                );
            }
        }
    }

    #[test]
    fn bounded_buffer_finish_reports_tokens_of_pushed_bytes() -> Result<(), OutputLimitExceeded> {
        let payload = b"Repository: repo\nFILE: a.txt\nHello \xec\x95\x88\xeb\x85\x95\n";
        let digest = BoundedBuffer::default().push_bytes(payload)?.finish();
        assert_eq!(digest.bytes, payload);
        assert_eq!(digest.estimated_tokens, estimate_tokens_from_bytes(payload));
        Ok(())
    }

    fn escape_with(spec: &[Escape; 256], value: &str) -> String {
        let buf = write_escaped(BoundedBuffer::default(), value, spec).unwrap();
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

        for &(spec, text, expected_escaped) in cases {
            assert_eq!(
                escape_with(spec, text),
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
                for (name, spec, model) in escapers() {
                    let expected: String = value.chars().map(model).collect();
                    prop_assert_eq!(escape_with(spec, &value), expected, "{}", name);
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
    ) -> Result<String, OutputLimitExceeded> {
        let collection = CollectionResult {
            label: label.to_string(),
            revision: revision.map(str::to_string),
            files: SortedFiles::from_file_records(files.iter().copied())
                .expect("test fixture has no file/directory collision"),
            skipped,
        };
        let buf = render_digest(BoundedBuffer::default(), &collection, format)?;
        Ok(String::from_utf8(buf.finish().bytes).unwrap())
    }

    fn render_text_digest(
        label: &str,
        revision: Option<&str>,
        files: &[FileRecord<'_>],
        skipped: usize,
    ) -> Result<String, OutputLimitExceeded> {
        render_digest_str(DigestFormat::Text, label, revision, files, skipped)
    }

    fn render_xml_digest(
        label: &str,
        revision: Option<&str>,
        files: &[FileRecord<'_>],
        skipped: usize,
    ) -> Result<String, OutputLimitExceeded> {
        render_digest_str(DigestFormat::Xml, label, revision, files, skipped)
    }

    #[test]
    fn escapes_tree_nodes_for_active_format() {
        let files = [FileRecord {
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
            let digest = render_digest_str(format, "repo", None, &files, 0).unwrap();
            assert!(digest.contains(tree), "{format:?}: {digest}");
        }
    }

    #[test]
    fn text_escapes_revision_and_filename_headers_and_tree() {
        let revision = "feature\\x\r\nFiles: 9";
        let files = [FileRecord {
            path: "x\x1b]0;title\x07.md",
            content: "content\n",
        }];
        let rendered = render_text_digest("repo", Some(revision), &files, 0).unwrap();

        assert_eq!(
            rendered.lines().nth(1),
            Some("Revision: feature\\\\x\\r\\nFiles: 9")
        );
        assert!(!rendered.contains(revision));
        assert!(!rendered.contains('\x1b'));
        assert!(!rendered.contains('\x07'));
        assert!(rendered.contains("x\u{FFFD}]0;title\u{FFFD}.md"));
    }

    #[test]
    fn text_streaming_matches_string_render() {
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
        let collection = CollectionResult {
            label: "my-repo".into(),
            revision: Some("v1.0".into()),
            files: SortedFiles::from_file_records(files)
                .expect("test fixture has no file/directory collision"),
            skipped: 2,
        };
        let buf = render_digest(BoundedBuffer::default(), &collection, DigestFormat::Text).unwrap();
        let digest = buf.finish();
        let streamed_str = std::str::from_utf8(&digest.bytes).unwrap();

        let expected = "\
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
        assert_eq!(streamed_str, expected);
    }

    #[test]
    fn xml_renders_in_deterministic_order() {
        let files = [
            FileRecord {
                path: "z.txt",
                content: "z < 10",
            },
            FileRecord {
                path: "a.txt",
                content: "a & b",
            },
        ];
        let xml_str = render_xml_digest("my-repo", Some("v1.0"), &files, 1).unwrap();
        let expected = "\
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
        assert_eq!(xml_str, expected);
    }

    #[test]
    fn xml_attr_escapes_whitespace_and_preserves_body() {
        let files = [FileRecord {
            path: "dir\nname\r\t\\back/file.rs",
            content: "fn main() {\n\tprintln!(\"hello\");\r\n}\n",
        }];
        let xml_str = render_xml_digest("my\trepo\n", Some("rev\r\n1"), &files, 0).unwrap();

        let expected = "\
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
        assert_eq!(xml_str, expected);
    }

    #[test]
    fn empty_file_omits_synthetic_newline_padding() {
        let files = [
            FileRecord {
                path: "empty.txt",
                content: "",
            },
            FileRecord {
                path: "newline.txt",
                content: "\n",
            },
        ];

        let xml_str = render_xml_digest("repo", None, &files, 0).unwrap();
        let expected_xml = "\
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
        assert_eq!(xml_str, expected_xml);

        let text_str = render_text_digest("repo", None, &files, 0).unwrap();
        let expected_text = "\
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
        assert_eq!(text_str, expected_text);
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
            let files = SortedFiles::from_file_records(
                paths.iter().map(|&path| FileRecord { path, content: "" }),
            )
            .unwrap();
            let buf = render_tree(BoundedBuffer::default(), &files, &[Escape::Pass; 256]).unwrap();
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
