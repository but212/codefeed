use std::ffi::{OsStr, OsString};
use std::path::PathBuf;

use crate::core::config::{DigestFormat, IngestReport, OutputTarget, RunConfig};
use crate::core::error::{DomainError, sanitize_single_line};
use crate::core::path::Subpath;
use crate::core::policy::{ExcludePatterns, Limits};
use crate::core::source::{GitRef, Source};

pub(crate) const HELP: &str = "\
Usage: codefeed <SOURCE> [options]

Arguments:
  <SOURCE>                path or repository URL to ingest; may appear anywhere

Options:
  -o, --output <PATH|->    write digest to <PATH> (default: digest.txt) or stdout (-)
  -r, --ref <REF>          git revision to check out for remote sources
  -p, --path <SUBPATH>     ingest only a relative subdirectory of the source
  -f, --format <text|xml>  serialize digest as text (default) or XML
  -x, --exclude <PATTERN>  exclude matching paths; repeatable, order preserved
  -h, --help               print this help and exit
  -V, --version            print version and exit
  --                       treat every following argument as <SOURCE>";

/// Text printed for `-V` and `--version`.
pub(crate) const VERSION: &str = concat!(env!("CARGO_PKG_NAME"), " ", env!("CARGO_PKG_VERSION"));

const STDOUT_ARG: &str = "-";
const DEFAULT_OUTPUT_FILE: &str = "digest.txt";

/// Action determined by parsing command-line arguments.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum CliAction {
    /// Print help text and exit successfully.
    Help,
    /// Print the version and exit successfully.
    Version,
    /// Execute ingestion using the resolved [`RunConfig`]. Boxed so that `Help` does not pay for the config's size.
    Run(Box<RunConfig>),
}

#[derive(Clone, Copy)]
enum Flag {
    Output,
    Reference,
    Subpath,
    Format,
    Exclude,
}

/// Option values folded in argument order. A repeated flag keeps its last value, except `--exclude`,
/// whose patterns accumulate in the order given.
#[derive(Default)]
struct Parsed {
    source: Option<OsString>,
    output: Option<OsString>,
    reference: Option<OsString>,
    subpath: Option<OsString>,
    format: Option<OsString>,
    exclude: Vec<OsString>,
}

impl Parsed {
    /// Stores one flag value; scalar flags keep only the last value, all validated in `finish`.
    fn with_value(mut self, flag: Flag, val: OsString) -> Self {
        match flag {
            Flag::Output => self.output = Some(val),
            Flag::Reference => self.reference = Some(val),
            Flag::Subpath => self.subpath = Some(val),
            Flag::Format => self.format = Some(val),
            Flag::Exclude => self.exclude.push(val),
        }
        self
    }

    /// Stores the source positional. A second one is rejected.
    fn with_positional(mut self, arg: OsString) -> Result<Self, DomainError> {
        if self.source.is_some() {
            return Err(DomainError::usage(format!(
                "unexpected argument '{}' found",
                arg.to_string_lossy()
            )));
        }
        self.source = Some(arg);
        Ok(self)
    }

    /// Resolves accumulated options into a [`CliAction::Run`].
    ///
    /// Validation runs in this fixed order (part of the CLI contract): `format` first (atomic and
    /// cheap), then UTF-8 decoding of `reference`, then UTF-8 decoding and `Subpath::new` for
    /// `subpath`, then UTF-8 decoding of `exclude`, then `source` presence and parsing, then
    /// `with_reference`, then output resolution (rejecting an empty `--output`), then
    /// `ExcludePatterns::new`.
    fn finish(self) -> Result<CliAction, DomainError> {
        let format = match self.format {
            None => DigestFormat::Text,
            Some(val) => match val.as_encoded_bytes() {
                b"text" => DigestFormat::Text,
                b"xml" => DigestFormat::Xml,
                _ => {
                    return Err(DomainError::usage(format!(
                        "invalid value '{}' for '--format <text|xml>'",
                        val.to_string_lossy()
                    )));
                }
            },
        };
        let into_utf8 = |val: OsString, label: &str| {
            val.into_string()
                .map_err(|_| DomainError::usage(format!("{label} must be valid utf-8")))
        };
        let reference = self
            .reference
            .map(|val| into_utf8(val, "git reference"))
            .transpose()?;
        let subpath = self
            .subpath
            .map(|val| into_utf8(val, "subpath").and_then(Subpath::new))
            .transpose()?;
        let exclude = self
            .exclude
            .into_iter()
            .map(|val| into_utf8(val, "exclude pattern"))
            .collect::<Result<Vec<_>, _>>()?;
        let source_os = self.source.ok_or_else(|| {
            DomainError::usage("the following required arguments were not provided: <SOURCE>")
        })?;

        let source = Source::parse_os(&source_os)?
            .with_reference(reference.map(GitRef::new).transpose()?)?;
        let output = match self.output {
            Some(val) if val == STDOUT_ARG => OutputTarget::Stdout,
            Some(val) if val.is_empty() => {
                return Err(DomainError::usage("--output cannot be empty"));
            }
            Some(val) => OutputTarget::File(val.into()),
            None => OutputTarget::File(PathBuf::from(DEFAULT_OUTPUT_FILE)),
        };
        Ok(CliAction::Run(Box::new(RunConfig {
            source,
            output,
            format,
            exclude: ExcludePatterns::new(exclude)?,
            limits: Limits::default(),
            subpath,
        })))
    }
}

/// Meaning of one argument in option position.
enum Arg {
    /// `--`: every later argument is positional.
    Separator,
    /// `-h` or `--help`.
    Help,
    /// `-V` or `--version`.
    Version,
    /// A value option, optionally carrying an inline `=` value.
    Flag {
        flag: Flag,
        inline: Option<OsString>,
    },
    /// An option-like argument that is not a known flag.
    Unknown,
    /// The source positional, including `-`.
    Positional,
}

/// Matches control tokens exactly; a value option is recognized only when followed by the end of
/// the argument or the `=` that separates an inline value, so attached values like `-ox=` stay
/// unknown. Only the fixed short/long prefixes are compared — the rest of the argument is never
/// scanned.
fn classify_arg(arg: &OsStr) -> Arg {
    let bytes = arg.as_encoded_bytes();
    match bytes {
        b"--" => return Arg::Separator,
        b"-h" | b"--help" => return Arg::Help,
        b"-V" | b"--version" => return Arg::Version,
        b"-" => return Arg::Positional,
        [b'-', ..] => {}
        _ => return Arg::Positional,
    }

    const FLAGS: &[(&[u8], Flag)] = &[
        (b"-o", Flag::Output),
        (b"--output", Flag::Output),
        (b"-r", Flag::Reference),
        (b"--ref", Flag::Reference),
        (b"-p", Flag::Subpath),
        (b"--path", Flag::Subpath),
        (b"-f", Flag::Format),
        (b"--format", Flag::Format),
        (b"-x", Flag::Exclude),
        (b"--exclude", Flag::Exclude),
    ];
    for (prefix, flag) in FLAGS {
        let Some(rest) = bytes.strip_prefix(*prefix) else {
            continue;
        };
        return match rest.first() {
            None => Arg::Flag {
                flag: *flag,
                inline: None,
            },
            Some(b'=') => Arg::Flag {
                flag: *flag,
                inline: Some(inline_value(arg, prefix.len() + 1)),
            },
            Some(_) => continue,
        };
    }
    Arg::Unknown
}

/// Extracts the value after the matched ASCII `flag=` prefix.
fn inline_value(arg: &OsStr, value_start: usize) -> OsString {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        OsStr::from_bytes(&arg.as_bytes()[value_start..]).to_os_string()
    }
    #[cfg(windows)]
    {
        use std::os::windows::ffi::{OsStrExt, OsStringExt};
        // Every byte of the matched ASCII prefix is also one UTF-16 code unit.
        let value: Vec<_> = arg.encode_wide().skip(value_start).collect();
        OsString::from_wide(&value)
    }
    #[cfg(not(any(unix, windows)))]
    OsString::from(&arg.to_string_lossy()[value_start..])
}

/// Parses `args` (skipping the binary name) into a [`CliAction`].
///
/// # Errors
///
/// Returns [`DomainError::Usage`] for invalid CLI syntax or option values, or a source error
/// for an invalid or unsupported source or revision.
pub(crate) fn parse<I, T>(args: I) -> Result<CliAction, DomainError>
where
    I: IntoIterator<Item = T>,
    T: Into<OsString>,
{
    let mut args = args.into_iter().map(Into::into);
    let _bin = args.next();

    // A help/version option can preempt the first error until `--` ends option parsing.
    let mut parsed_result = Ok(Parsed::default());
    while let Some(arg) = args.next() {
        match classify_arg(&arg) {
            Arg::Separator => {
                return args
                    .try_fold(parsed_result?, Parsed::with_positional)?
                    .finish();
            }
            Arg::Help => return Ok(CliAction::Help),
            Arg::Version => return Ok(CliAction::Version),
            Arg::Flag { flag, inline } => {
                // The value position consumes one token even after an earlier error.
                let Some(value) = inline.or_else(|| args.next()) else {
                    parsed_result?;
                    return Err(DomainError::usage(format!(
                        "a value is required for '{}' but none was supplied",
                        arg.to_string_lossy()
                    )));
                };
                parsed_result = parsed_result.map(|parsed| parsed.with_value(flag, value));
            }
            Arg::Unknown => {
                if parsed_result.is_ok() {
                    parsed_result = Err(DomainError::usage(format!(
                        "unknown option: {}",
                        arg.to_string_lossy()
                    )));
                }
            }
            Arg::Positional => {
                parsed_result = parsed_result.and_then(|parsed| parsed.with_positional(arg));
            }
        }
    }
    parsed_result?.finish()
}

/// One-line summary of a finished run, naming where the digest went.
#[must_use]
pub(crate) fn completion_message(report: &IngestReport, output: &OutputTarget) -> String {
    let included = report.included_files;
    let skipped = report.skipped_files;
    let tokens = report.estimated_tokens;
    let destination = match output {
        OutputTarget::File(path) => sanitize_single_line(path.to_string_lossy()),
        OutputTarget::Stdout => "to stdout".to_string(),
    };
    let file_suffix = if included == 1 { "" } else { "s" };
    let token_suffix = if tokens == 1 { "" } else { "s" };
    format!(
        "Wrote {destination} ({included} file{file_suffix}, {skipped} skipped, ~{tokens} token{token_suffix})"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    use crate::core::source::GitRef;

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
                "Wrote a\u{FFFD}[2J b.txt (1 file, 0 skipped, ~1 token)",
            ),
        ];
        for (output, included_files, skipped_files, estimated_tokens, expected) in cases {
            let report = IngestReport {
                included_files,
                skipped_files,
                estimated_tokens,
            };
            assert_eq!(completion_message(&report, &output), expected);
        }
    }

    /// An argument value that is not valid Unicode on the current platform.
    #[cfg(unix)]
    fn non_utf8_os_value() -> std::ffi::OsString {
        use std::os::unix::ffi::OsStringExt;
        std::ffi::OsString::from_vec(vec![0xff])
    }

    /// An argument value that is not valid Unicode on the current platform.
    #[cfg(windows)]
    fn non_utf8_os_value() -> std::ffi::OsString {
        use std::os::windows::ffi::OsStringExt;
        std::ffi::OsString::from_wide(&[0xD800])
    }

    fn parse_run<I, T>(args: I) -> RunConfig
    where
        I: IntoIterator<Item = T>,
        T: Into<OsString>,
    {
        match parse(args).expect("expected parse to succeed") {
            CliAction::Run(config) => *config,
            other => panic!("expected Run action, got {other:?}"),
        }
    }

    #[test]
    fn cli_parses_valid_invocations() {
        let standard_cases: [&[&str]; 3] = [
            &["codefeed", ".", "--format", "xml", "--output", "-"],
            &["codefeed", "-f", "xml", "-o", "-", "."],
            &["codefeed", "--format=xml", "-o=-", "."],
        ];
        for args in standard_cases {
            let config = parse_run(args.iter().copied());
            assert!(matches!(config.source, Source::Local(_)));
            assert_eq!(config.format, DigestFormat::Xml);
            assert_eq!(config.output, OutputTarget::Stdout);
        }

        for path in ["-notes.txt", "a=b", "-/.", "--help"] {
            let arg = format!("--output={path}");
            let config = parse_run(["codefeed", ".", &arg]);
            assert!(
                matches!(config.output, OutputTarget::File(file) if file.as_os_str() == path),
                "{arg}"
            );
        }

        let config = parse_run(["codefeed", "--", "-weird-path"]);
        assert_eq!(config.source, Source::Local(PathBuf::from("-weird-path")));

        let config = parse_run(["codefeed", "-o", "-", "--", "-"]);
        assert_eq!(config.source, Source::Local(PathBuf::from("-")));
        assert_eq!(config.output, OutputTarget::Stdout);

        let config = parse_run([
            "codefeed",
            "https://github.com/rust-lang/cargo",
            "--ref=.", // Only the final revision is validated against the source.
            "--ref",
            "main",
        ]);
        assert_eq!(
            config.source,
            Source::github("rust-lang", "cargo", Some(GitRef::new("main").unwrap())).unwrap()
        );

        let config = parse_run(["codefeed", "https://github.com/a/b", "--ref=--version"]);
        assert_eq!(
            config.source,
            Source::github("a", "b", Some(GitRef::new("--version").unwrap())).unwrap()
        );

        let config = parse_run([
            "codefeed",
            ".",
            "-x",
            "build/",
            "--exclude",
            "*.log",
            "--exclude=*.tmp",
            "-x=target",
        ]);
        assert_eq!(
            config.exclude,
            ExcludePatterns::new(["build/", "*.log", "*.tmp", "target"]).unwrap()
        );

        let config = parse_run(["codefeed", ".", "--exclude=-foo"]);
        assert_eq!(config.exclude, ExcludePatterns::new(["-foo"]).unwrap());

        // Only the exclusion flag accumulates: a repeated `--format` keeps its last value.
        let config = parse_run(["codefeed", ".", "-f", "xml", "-f", "text"]);
        assert_eq!(config.format, DigestFormat::Text);
        assert_eq!(config.exclude, ExcludePatterns::default());

        // Space-separated and inline `=` values accept the same dash-prefixed inputs.
        let spaced = parse_run([
            "codefeed",
            "https://github.com/rust-lang/cargo",
            "-o",
            "-out.txt",
            "-r",
            "-branch",
            "-p",
            "crates/core/",
            "-x",
            "-foo",
        ]);
        let inline = parse_run([
            "codefeed",
            "https://github.com/rust-lang/cargo",
            "-o=-out.txt",
            "-r=-branch",
            "--path=crates/core",
            "-x=-foo",
        ]);
        assert_eq!(spaced, inline);
        assert_eq!(spaced.subpath, Some(Subpath::new("crates/core").unwrap()));
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn cli_rejects_invalid_invocations() {
        const GH: &str = "https://github.com/rust-lang/cargo";
        // (argv, fragment unique to the failing branch, optional fragment that must be absent).
        // Inline `=` and space-separated flag values share the same value acceptance rules.
        let cases: &[(&[&str], &str, Option<&str>)] = &[
            (&["codefeed"], "required arguments were not provided", None),
            (
                &["codefeed", "--ref", ""],
                "required arguments were not provided",
                None,
            ),
            (
                &["codefeed", "--output=--help"],
                "required arguments were not provided",
                None,
            ),
            (
                &["codefeed", "--ref=--version"],
                "required arguments were not provided",
                None,
            ),
            (
                &["codefeed", "src", "tests"],
                "unexpected argument 'tests'",
                None,
            ),
            (
                &["codefeed", "--", ".", "extra"],
                "unexpected argument 'extra'",
                None,
            ),
            (
                &["codefeed", ".", "--bogus"],
                "unknown option: --bogus",
                None,
            ),
            (
                &["codefeed", ".", "--unknown"],
                "unknown option: --unknown",
                Some("invalid source"),
            ),
            (&["codefeed", "--help=x"], "unknown option: --help=x", None),
            (&["codefeed", "-ox="], "unknown option: -ox=", None),
            (
                &["codefeed", "--format=xml=x"],
                "invalid value 'xml=x' for '--format",
                None,
            ),
            (
                &["codefeed", ".", "--exclude=[[:digit:]]", "--ref=main"],
                "reference is only valid for remote sources",
                None,
            ),
            (
                &["codefeed", ".", "--ref", "main"],
                "reference is only valid for remote sources",
                None,
            ),
            (
                &["codefeed", ".", "--ref", ""],
                "reference cannot be empty",
                None,
            ),
            (
                &["codefeed", GH, "--ref", ""],
                "reference cannot be empty",
                None,
            ),
            (
                &["codefeed", GH, "--ref", "   "],
                "reference cannot be empty",
                None,
            ),
            (
                &["codefeed", "--ref", "--version"],
                "required arguments were not provided",
                None,
            ),
            (
                &["codefeed", ".", "--output"],
                "a value is required for '--output'",
                None,
            ),
            (
                &["codefeed", "--output", "--help"],
                "required arguments were not provided",
                None,
            ),
            (
                &["codefeed", "src", "-f", "-"],
                "invalid value '-' for '--format",
                None,
            ),
            (
                &["codefeed", ".", "--format"],
                "a value is required for '--format'",
                Some("invalid source"),
            ),
            (
                &["codefeed", "src", "--format", "-"],
                "invalid value '-' for '--format",
                None,
            ),
            (
                &["codefeed", ".", "-x"],
                "a value is required for '-x'",
                None,
            ),
            (
                &["codefeed", ".", "-f", "yaml"],
                "invalid value 'yaml' for '--format",
                None,
            ),
            (
                &["codefeed", "src", "--format=-x"],
                "invalid value '-x' for '--format",
                None,
            ),
            (
                &["codefeed", ".", "-x", "[[:digit:]]"],
                "invalid value '[[:digit:]]' for '--exclude",
                None,
            ),
            (
                &["codefeed", ".", "--exclude", "foo\\"],
                "invalid value 'foo\\' for '--exclude",
                None,
            ),
            (
                &["codefeed", ".", "--output="],
                "--output cannot be empty",
                None,
            ),
            (&["codefeed", ".", "-o="], "--output cannot be empty", None),
            (
                &["codefeed", ".", "--output", ""],
                "--output cannot be empty",
                None,
            ),
            (
                &["codefeed", "a", "b", "--unknown"],
                "unexpected argument 'b' found",
                Some("unknown option"),
            ),
        ];
        for &(args, fragment, absent) in cases {
            let err = parse(args.iter().copied()).expect_err(&format!("{args:?}"));
            let rendered = err.to_string();
            assert!(rendered.contains(fragment), "{args:?}: {rendered}");
            if let Some(absent) = absent {
                assert!(!rendered.contains(absent), "{args:?}: {rendered}");
            }
        }
    }

    #[test]
    fn cli_argument_errors_are_single_line_without_control_characters() {
        let cases: [&[&str]; 3] = [
            &["codefeed", ".", "\x1b[2J"],
            &["codefeed", "--\x1b[2J"],
            &["codefeed", ".", "-f", "x\x1b"],
        ];
        for args in cases {
            let rendered = parse(args.iter().copied()).unwrap_err().to_string();
            assert!(
                !rendered.chars().any(char::is_control),
                "{args:?}: {rendered:?}"
            );
        }

        let err = parse(["codefeed", ".", "\x1b[2J"]).unwrap_err();
        assert_eq!(err.to_string(), "unexpected argument '\u{FFFD}[2J' found");
    }

    #[test]
    fn cli_control_flags_take_precedence_respecting_double_dash() {
        let action_cases: &[(&[&str], CliAction)] = &[
            (&["codefeed", "--help"], CliAction::Help),
            (&["codefeed", ".", "-h"], CliAction::Help),
            (&["codefeed", "--ref", "", "--help"], CliAction::Help),
            (&["codefeed", "--help", "--ref", ""], CliAction::Help),
            // Eagerly detected errors before the flag do not mask it either.
            (&["codefeed", "-f", "yaml", "--help"], CliAction::Help),
            (&["codefeed", "--bogus", "--help"], CliAction::Help),
            (&["codefeed", "a", "b", "--help"], CliAction::Help),
            (&["codefeed", "-x", "[", "-h"], CliAction::Help),
            (&["codefeed", "-h", "-V"], CliAction::Help),
            (&["codefeed", "--version"], CliAction::Version),
            (&["codefeed", ".", "-V"], CliAction::Version),
            // Version takes precedence over later and earlier argument errors.
            (&["codefeed", "--ref", "", "-V"], CliAction::Version),
            (&["codefeed", "--bogus", "-V"], CliAction::Version),
            // The first of `-h` and `-V` wins.
            (&["codefeed", "-V", "-h"], CliAction::Version),
            // A separate-token option consumes one token even after an earlier error.
            (
                &["codefeed", "--bogus", "--output", "--", "--help"],
                CliAction::Help,
            ),
            (
                &["codefeed", "--output", "--help", "-V"],
                CliAction::Version,
            ),
        ];
        for &(args, ref expected) in action_cases {
            assert_eq!(parse(args.iter().copied()).unwrap(), *expected, "{args:?}");
        }

        // After `--`, `-h` and `-V` are positionals, so earlier errors or source parsing apply.
        for (args, fragment) in [
            (
                &["codefeed", "--", "a", "-h"][..],
                "unexpected argument '-h'",
            ),
            (
                &["codefeed", "--bogus", "--", "-h"][..],
                "unknown option: --bogus",
            ),
            (
                &["codefeed", "--bogus", "-o", "-h"][..],
                "unknown option: --bogus",
            ),
            (
                &["codefeed", "--bogus", "--output"][..],
                "unknown option: --bogus",
            ),
        ] {
            let err = parse(args.iter().copied()).unwrap_err();
            assert!(err.to_string().contains(fragment), "{args:?}: {err}");
        }

        let config = parse_run(["codefeed", "--", "-V"]);
        assert_eq!(config.source, Source::Local(PathBuf::from("-V")));
    }

    #[cfg(any(unix, windows))]
    #[test]
    fn cli_handles_non_utf8_arguments() {
        const GH: &str = "https://github.com/owner/repo";
        let cases = [
            (".", "-f", "invalid value '\u{FFFD}' for '--format"),
            (GH, "--ref", "git reference must be valid utf-8"),
            (".", "-x", "exclude pattern must be valid utf-8"),
        ];
        for (source, flag, fragment) in cases {
            let mut inline = OsString::from(format!("{flag}="));
            inline.push(non_utf8_os_value());
            let separate = [OsString::from(flag), non_utf8_os_value()];
            for values in [separate.as_slice(), std::slice::from_ref(&inline)] {
                let args = [OsStr::new("codefeed"), OsStr::new(source)]
                    .into_iter()
                    .chain(values.iter().map(OsString::as_os_str));
                let err = parse(args).unwrap_err();
                assert!(err.to_string().contains(fragment), "{flag}: {err}");
            }
        }

        let mut path = OsString::from("-notes-");
        path.push(non_utf8_os_value());

        let mut arg = OsString::from("--output=");
        arg.push(&path);
        let config = parse_run([OsStr::new("codefeed"), OsStr::new("."), &arg]);
        assert_eq!(config.output, OutputTarget::File(path.clone().into()));

        // Non-UTF-8 `--exclude` validation is deferred to `finish`, so earlier syntax errors win.
        let err = parse([
            OsStr::new("codefeed"),
            OsStr::new("."),
            OsStr::new("-x"),
            &non_utf8_os_value(),
            OsStr::new("--unknown"),
        ])
        .unwrap_err();
        assert!(err.to_string().contains("unknown option"), "{err}");

        let args = [
            OsStr::new("codefeed"),
            OsStr::new("."),
            OsStr::new("-o"),
            &path,
        ];
        let spaced_config = parse_run(args);
        assert_eq!(
            spaced_config.output,
            OutputTarget::File(path.clone().into())
        );

        let mut raw_source = OsString::new();
        raw_source.push(non_utf8_os_value());
        let args = [OsStr::new("codefeed"), raw_source.as_os_str()];
        let config = parse_run(args);
        assert!(
            matches!(&config.source, Source::Local(path) if path.as_os_str() == raw_source),
            "expected local path source: {raw_source:?}"
        );

        for prefix in ["-", "--unknown="] {
            let mut raw_opt = OsString::from(prefix);
            raw_opt.push(non_utf8_os_value());
            let err = parse([OsStr::new("codefeed"), raw_opt.as_os_str()]).unwrap_err();
            assert!(
                err.to_string().starts_with("unknown option: "),
                "{prefix}: {err}"
            );

            let config = parse_run([
                OsStr::new("codefeed"),
                OsStr::new("--"),
                raw_opt.as_os_str(),
            ]);
            assert!(
                matches!(&config.source, Source::Local(path) if path.as_os_str() == raw_opt),
                "expected local path source after --: {raw_opt:?}"
            );
        }
    }

    #[cfg(any(unix, windows))]
    #[test]
    fn cli_last_wins_overwrites_earlier_invalid_scalar_values() {
        const GH: &str = "https://github.com/owner/repo";
        // Scalar flag last-wins symmetry: earlier invalid values (domain or encoding) are overwritten.
        let config = parse_run(["codefeed", ".", "-f", "yaml", "-f", "text"]);
        assert_eq!(config.format, DigestFormat::Text);

        let bad_ref = non_utf8_os_value();
        let config = parse_run([
            OsStr::new("codefeed"),
            OsStr::new(GH),
            OsStr::new("--ref"),
            &bad_ref,
            OsStr::new("--ref"),
            OsStr::new("main"),
        ]);
        assert!(matches!(
            config.source,
            Source::Remote(crate::core::source::RemoteSource {
                reference: Some(ref r),
                ..
            }) if &**r == "main"
        ));
    }
}
