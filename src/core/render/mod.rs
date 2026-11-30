//! Digest rendering (text and XML), token estimation, and output size cap enforcement.

use crate::core::error::DomainError;
use crate::core::model::{CollectionResult, DigestFormat};
use crate::core::policy::{ASCII_BYTES_PER_TOKEN, MAX_OUTPUT_SIZE_USIZE};

mod formats;
mod tree;

use formats::render_digest;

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
            limit: crate::core::policy::MAX_OUTPUT_SIZE,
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::error::DomainError;
    use crate::core::path::NormalizedPath;
    use crate::core::storage::{FileRecord, FileStorage, SortedFiles};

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
            let storage: FileStorage = records.into_iter().collect();
            let raw_bytes = storage.total_bytes();

            let collection = CollectionResult {
                label: label.to_string(),
                revision: None,
                files: SortedFiles::new(storage)
                    .expect("test fixture has no file/directory collision"),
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
        let storage = [
            ("src/main.rs", "fn main() {}\r\n"),
            ("src/a&b/c.txt", "a < b & \"c\" 'd'\u{FFFE}\x0C tail"),
            ("README.md", "héllo 한글 🦀\n"),
        ]
        .into_iter()
        .try_fold(FileStorage::new(), |storage, (path, content)| {
            storage.push(&NormalizedPath::from(path), content)
        })?;
        let collection = CollectionResult {
            label: "repo".into(),
            revision: Some("abc123".into()),
            files: SortedFiles::new(storage).expect("test fixture has no file/directory collision"),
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
        let storage = FileStorage::new().push(&NormalizedPath::from(path), &content)?;
        let collection = CollectionResult {
            label: "repo".into(),
            revision: None,
            files: SortedFiles::new(storage).expect("test fixture has no file/directory collision"),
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
            files: SortedFiles::new(files.into_iter().collect())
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
    fn bounded_buffer_limit_is_exact_at_every_boundary() {
        for limit in 0..=8u64 {
            let full = BoundedBuffer::with_limit(0, limit)
                .push_bytes(&vec![
                    b'x';
                    usize::try_from(limit).expect("limit fits in usize")
                ])
                .expect("content at the limit fits");
            assert_eq!(
                full.push_bytes(b"x").err(),
                Some(OutputLimitExceeded),
                "limit {limit}"
            );
        }
    }

    #[test]
    fn estimate_tokens_boundaries() {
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
    }

    #[test]
    fn estimate_tokens_matches_reference_definition() {
        // Reference: the heuristic from README.md (Output) with the ratio from src/core/policy/limits.rs, written as a single loop.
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
}
