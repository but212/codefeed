use std::fmt::{self, Display, Formatter};
use std::ops::Deref;

/// Replaces tabs, CR, and LF with spaces and all other control characters with `U+FFFD`, so
/// embedded user/remote text renders on one line without terminal escape injection (I-04).
#[must_use]
pub(crate) fn sanitize_single_line(text: impl Into<String>) -> String {
    let text = text.into();
    // Fast path: no control characters, so return the input unchanged (zero allocation).
    let Some((first, _)) = text.char_indices().find(|(_, c)| c.is_control()) else {
        return text;
    };
    let mut out = String::with_capacity(text.len());
    out.push_str(&text[..first]);
    for c in text[first..].chars() {
        match c {
            '\t' | '\r' | '\n' => out.push(' '),
            c if c.is_control() => out.push('\u{FFFD}'),
            c => out.push(c),
        }
    }
    out
}

/// Error text that may echo user input or a remote payload. It holds no control character (I-04):
/// the only constructor sanitizes, so every error that stores one renders safely.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ErrorDetail(String);

impl ErrorDetail {
    /// Creates a detail from `text`, replacing tabs, CR, and LF with spaces and all other control
    /// characters with `U+FFFD` (unlike digest header escaping, keeping stderr diagnostics single-line).
    ///
    /// # Examples
    ///
    /// ```
    /// use codefeed::ErrorDetail;
    ///
    /// let detail = ErrorDetail::new(Box::<str>::from("one\ntwo"));
    /// assert_eq!(&*detail, "one two");
    /// ```
    #[must_use]
    pub fn new(text: impl Into<String>) -> Self {
        Self(sanitize_single_line(text))
    }
}

impl Deref for ErrorDetail {
    type Target = str;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl PartialEq<str> for ErrorDetail {
    fn eq(&self, other: &str) -> bool {
        self.0 == other
    }
}

impl PartialEq<&str> for ErrorDetail {
    fn eq(&self, other: &&str) -> bool {
        self.0 == *other
    }
}

impl Display for ErrorDetail {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// Diagnostic details for an exceeded candidate count or output size limit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LimitExceededError {
    /// The limit that was exceeded (file count or output bytes).
    pub limit: u64,
    /// Top entries contributing to the overflow, as `(name/path, count/size)`.
    pub largest: Vec<(ErrorDetail, usize)>,
}

/// Pure domain rule rejection produced by `crate::core`.
///
/// All text payloads are wrapped in [`ErrorDetail`] (I-04), so embedded user/remote text is
/// single-line and control-character-free.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum DomainError {
    /// CLI usage error or missing argument.
    Usage(ErrorDetail),
    /// Candidate file budget exceeded.
    CandidateLimitExceeded(Box<LimitExceededError>),
    /// Source string or CLI argument is syntactically invalid.
    InvalidSource(ErrorDetail),
    /// Source scheme or host is unsupported (e.g. unsupported host or SSH).
    UnsupportedSource(ErrorDetail),
    /// Repository metadata or API response payload is malformed.
    InvalidMetadata(ErrorDetail),
    /// Rendered digest exceeds the maximum allowed output size.
    OutputTooLarge(Box<LimitExceededError>),
}

const _: () = assert!(size_of::<DomainError>() <= 32);

impl DomainError {
    /// Constructs a [`Usage`](Self::Usage) error. The message is sanitized because it may echo user input.
    #[cold]
    #[must_use]
    pub(crate) fn usage(message: impl Into<String>) -> Self {
        Self::Usage(ErrorDetail::new(message))
    }

    /// Constructs a [`CandidateLimitExceeded`](Self::CandidateLimitExceeded) error with diagnostic directory counts.
    /// The directory names are sanitized.
    #[cold]
    #[must_use]
    pub(crate) fn candidate_limit_exceeded(limit: usize, largest_dirs: &[(&str, usize)]) -> Self {
        Self::CandidateLimitExceeded(boxed_limit_exceeded(limit as u64, largest_dirs))
    }

    /// Constructs an [`InvalidSource`](Self::InvalidSource) error. The message is sanitized because it may echo user input.
    #[cold]
    #[must_use]
    pub(crate) fn invalid_source(message: impl Into<String>) -> Self {
        Self::InvalidSource(ErrorDetail::new(message))
    }

    /// Constructs an [`UnsupportedSource`](Self::UnsupportedSource) error. The message is sanitized because it may echo user input.
    #[cold]
    #[must_use]
    pub(crate) fn unsupported_source(message: impl Into<String>) -> Self {
        Self::UnsupportedSource(ErrorDetail::new(message))
    }

    /// Constructs an [`InvalidMetadata`](Self::InvalidMetadata) error. The message is sanitized because it may echo remote payload.
    #[cold]
    #[must_use]
    pub(crate) fn invalid_metadata(message: impl Into<String>) -> Self {
        Self::InvalidMetadata(ErrorDetail::new(message))
    }

    /// Constructs an [`OutputTooLarge`](Self::OutputTooLarge) error with diagnostic largest file entries.
    /// The file names are sanitized.
    #[cold]
    #[must_use]
    pub(crate) fn output_too_large(limit: u64, largest_files: &[(&str, usize)]) -> Self {
        Self::OutputTooLarge(boxed_limit_exceeded(limit, largest_files))
    }
}

fn boxed_limit_exceeded(limit: u64, entries: &[(&str, usize)]) -> Box<LimitExceededError> {
    Box::new(LimitExceededError {
        limit,
        largest: entries
            .iter()
            .map(|&(name, count)| (ErrorDetail::new(name), count))
            .collect(),
    })
}

impl Display for DomainError {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        match self {
            Self::Usage(message) => f.write_str(message),
            Self::CandidateLimitExceeded(err) => {
                write!(f, "repository contains more than {} files", err.limit)?;
                fmt_largest(f, "largest directories", &err.largest, |f, count| {
                    write!(f, "{count} files")
                })
            }
            Self::InvalidSource(message) => write!(f, "invalid source: {message}"),
            Self::UnsupportedSource(message) => write!(f, "unsupported source: {message}"),
            Self::InvalidMetadata(message) => write!(f, "invalid repository metadata: {message}"),
            Self::OutputTooLarge(err) => {
                f.write_str("digest exceeds the ")?;
                fmt_size(f, err.limit)?;
                f.write_str(" output limit")?;
                fmt_largest(f, "largest files", &err.largest, |f, size| {
                    fmt_size(f, size as u64)
                })
            }
        }
    }
}

fn fmt_largest(
    f: &mut Formatter<'_>,
    heading: &str,
    entries: &[(ErrorDetail, usize)],
    fmt_value: impl Fn(&mut Formatter<'_>, usize) -> fmt::Result,
) -> fmt::Result {
    if entries.is_empty() {
        return Ok(());
    }
    write!(f, "\n{heading}:")?;
    for (name, value) in entries {
        write!(f, "\n  - {name} (")?;
        fmt_value(f, *value)?;
        f.write_str(")")?;
    }
    Ok(())
}

impl std::error::Error for DomainError {}

/// Formats `bytes` as a human-readable size (B/KiB/MiB, one decimal, exact ties rounded to even).
fn fmt_size(f: &mut impl fmt::Write, bytes: u64) -> fmt::Result {
    const KIB: u128 = 1024;
    const MIB: u128 = 1024 * 1024;

    let bytes = u128::from(bytes);
    if bytes < KIB {
        return write!(f, "{bytes} B");
    }

    // Round exact ties to even.
    let tenths = |unit: u128| {
        let (quotient, remainder) = (bytes * 10 / unit, bytes * 10 % unit);
        quotient + u128::from(remainder > unit / 2 || (remainder == unit / 2 && quotient % 2 != 0))
    };

    let kib_tenths = tenths(KIB);
    let (size, unit) = if kib_tenths >= 10 * KIB {
        (tenths(MIB), "MiB")
    } else {
        (kib_tenths, "KiB")
    };
    write!(f, "{}.{} {unit}", size / 10, size % 10)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::policy::{MAX_FILE_COUNT, MAX_OUTPUT_SIZE};

    #[test]
    fn format_size_boundary_cases() {
        let cases = [
            (0, "0 B"),
            (1023, "1023 B"),
            (1024, "1.0 KiB"),
            (1280, "1.2 KiB"),
            (1792, "1.8 KiB"),
            (1_048_524, "1023.9 KiB"),
            (1_048_525, "1.0 MiB"),
            (1_048_575, "1.0 MiB"),
            (1_048_576, "1.0 MiB"),
            (1_310_720, "1.2 MiB"),
            (1_835_008, "1.8 MiB"),
            (2_097_152, "2.0 MiB"),
            (1_073_741_824, "1024.0 MiB"),
        ];

        for (bytes, expected) in cases {
            let mut out = String::new();
            fmt_size(&mut out, bytes as u64).expect("format into String");
            assert_eq!(out, expected, "failed for {bytes} bytes");
        }
        let mut max_out = String::new();
        fmt_size(&mut max_out, usize::MAX as u64).expect("format into String");
        assert!(max_out.ends_with(" MiB"));
    }

    #[test]
    fn error_text_is_sanitized_at_construction() {
        let clean = DomainError::usage("plain error message");
        assert!(matches!(&clean, DomainError::Usage(m) if m == "plain error message"));

        let input = "hello\tworld\r\nfoo\x1b[31mbar\x07baz\x7fdel\u{80}c1";
        let sanitized = DomainError::usage(input);
        assert!(matches!(
            &sanitized,
            DomainError::Usage(m) if m == "hello world  foo\u{FFFD}[31mbar\u{FFFD}baz\u{FFFD}del\u{FFFD}c1"
        ));
    }

    #[test]
    fn every_message_variant_renders_sanitized_text() {
        let raw = "a\x1b[2J\nb";
        let cases = [
            DomainError::usage(raw),
            DomainError::invalid_source(raw),
            DomainError::unsupported_source(raw),
            DomainError::invalid_metadata(raw),
        ];
        for err in cases {
            let rendered = err.to_string();
            assert!(!rendered.contains('\x1b'), "ESC leaked: {rendered:?}");
            assert!(!rendered.contains('\n'), "newline leaked: {rendered:?}");
        }
        assert_eq!(DomainError::usage(raw).to_string(), "a\u{FFFD}[2J b");

        assert_eq!(
            DomainError::output_too_large(7 * 1024 * 1024, &[]).to_string(),
            "digest exceeds the 7.0 MiB output limit"
        );
        assert_eq!(
            DomainError::output_too_large(512, &[]).to_string(),
            "digest exceeds the 512 B output limit"
        );
        assert_eq!(
            DomainError::output_too_large(1536, &[]).to_string(),
            "digest exceeds the 1.5 KiB output limit"
        );

        assert_eq!(
            DomainError::candidate_limit_exceeded(0, &[]).to_string(),
            "repository contains more than 0 files"
        );
        let candidates =
            DomainError::candidate_limit_exceeded(MAX_FILE_COUNT, &[("d\x1b]0;t\x07/", 3)])
                .to_string();
        assert_eq!(
            candidates,
            format!(
                "repository contains more than {MAX_FILE_COUNT} files\nlargest directories:\n  - d\u{FFFD}]0;t\u{FFFD}/ (3 files)"
            )
        );

        let mib = MAX_OUTPUT_SIZE / (1024 * 1024);
        let output =
            DomainError::output_too_large(MAX_OUTPUT_SIZE, &[("f\x1b[31m\n.txt", 1)]).to_string();
        assert_eq!(
            output,
            format!(
                "digest exceeds the {mib}.0 MiB output limit\nlargest files:\n  - f\u{FFFD}[31m .txt (1 B)"
            )
        );
    }

    /// A formatting sink that rejects any write which would exceed `remaining` bytes.
    struct FailingSink {
        remaining: usize,
    }

    impl std::fmt::Write for FailingSink {
        fn write_str(&mut self, s: &str) -> fmt::Result {
            self.remaining = self.remaining.checked_sub(s.len()).ok_or(std::fmt::Error)?;
            Ok(())
        }
    }

    #[test]
    fn display_propagates_sink_failure_at_every_write() {
        use std::fmt::Write as _;

        let errors = [
            DomainError::candidate_limit_exceeded(MAX_FILE_COUNT, &[("dir_a", 3), ("dir_b", 2)]),
            DomainError::output_too_large(MAX_OUTPUT_SIZE, &[("big.txt", 2_000_000)]),
        ];
        for err in errors {
            let full = err.to_string();
            // A sink with exactly `full.len()` bytes accepts every write.
            let mut exact = FailingSink {
                remaining: full.len(),
            };
            write!(exact, "{err}").expect("sink with exact capacity accepts all writes");

            // Any shorter sink must fail, whichever `write!` in `Display` crosses the boundary.
            for capacity in 0..full.len() {
                let mut sink = FailingSink {
                    remaining: capacity,
                };
                assert!(
                    write!(sink, "{err}").is_err(),
                    "capacity {capacity}: {full:?}"
                );
            }
        }
    }

    mod properties {
        use super::*;
        use proptest::prelude::*;

        /// Arbitrary characters mixed with the C0 and C1 control ranges.
        fn text() -> impl Strategy<Value = String> {
            prop::collection::vec(
                prop_oneof![
                    3 => any::<char>(),
                    2 => prop::char::range('\0', '\u{9f}'),
                ],
                0..64,
            )
            .prop_map(String::from_iter)
        }

        proptest! {
            #![proptest_config(crate::core::proptest_config())]

            /// Sanitized constructor output is one line without control characters, the same
            /// length in characters, and keeps every non-control character in place.
            #[test]
            fn sanitized_detail_has_no_control_characters(input in text()) {
                let detail = DomainError::usage(input.as_str());
                let DomainError::Usage(detail) = detail else { unreachable!() };
                prop_assert!(!detail.chars().any(char::is_control), "{:?}", detail);
                prop_assert_eq!(detail.chars().count(), input.chars().count());
                for (before, after) in input.chars().zip(detail.chars()) {
                    if !before.is_control() {
                        prop_assert_eq!(before, after);
                    }
                }
            }
        }
    }
}
