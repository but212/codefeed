use std::env;
use std::error::Error;
use std::ffi::OsStr;
use std::fs;
use std::io;
use std::path::Path;
use std::process::{Command, Output, Stdio};

#[path = "../src/shell/testing/temp_dir.rs"]
mod temp_dir;
use temp_dir::TempDirGuard;

fn run(args: impl IntoIterator<Item = impl AsRef<OsStr>>) -> Output {
    Command::new(env!("CARGO_BIN_EXE_codefeed"))
        .args(args)
        .output()
        .expect("CLI process should start")
}

fn run_in(dir: &Path, args: impl IntoIterator<Item = impl AsRef<OsStr>>) -> Output {
    Command::new(env!("CARGO_BIN_EXE_codefeed"))
        .current_dir(dir)
        .args(args)
        .output()
        .expect("CLI process should start")
}

#[test]
fn help_and_version_exit_successfully_without_ingesting() {
    let expected_help = "Usage: codefeed <SOURCE> [options]\n\nArguments:\n  <SOURCE>                path or repository URL to ingest; may appear anywhere\n\nOptions:\n  -o, --output <PATH|->    write digest to <PATH> (default: digest.txt) or stdout (-)\n  -r, --ref <REF>          git revision to check out for remote sources\n  -p, --path <SUBPATH>     ingest only a relative subdirectory of the source\n  -f, --format <text|xml>  serialize digest as text (default) or XML\n  -x, --exclude <PATTERN>  exclude matching paths; repeatable, order preserved\n  -h, --help               print this help and exit\n  -V, --version            print version and exit\n  --                       treat every following argument as <SOURCE>\n";
    let expected_version = format!("codefeed {}\n", env!("CARGO_PKG_VERSION"));
    let cases: [(&[&str], &str); 2] = [
        (&[".", "--help"], expected_help),
        (&[".", "-V"], &expected_version),
    ];
    for (args, expected_stdout) in cases {
        let dir = TempDirGuard::new("meta_action").expect("create CLI fixture directory");
        let output = run_in(&dir, args);
        assert!(
            output.status.success(),
            "args: {args:?}, output: {output:?}"
        );
        assert_eq!(
            String::from_utf8_lossy(&output.stdout),
            expected_stdout,
            "args: {args:?}"
        );
        assert!(output.stderr.is_empty(), "args: {args:?}");
        assert!(!dir.join("digest.txt").exists(), "args: {args:?}");
    }
}

#[test]
fn invalid_invocation_exits_one_with_an_error_line() {
    let root = TempDirGuard::new("missing_source").expect("create CLI fixture directory");
    let missing = root.join("does_not_exist");
    let missing_arg = missing.to_str().expect("temp path should be UTF-8");

    for (args, expected_stderr, forbidden_stderr) in [
        (
            &["https://codeberg.org/only-owner"][..],
            "error: invalid source: expected https://codeberg.org/<owner>/<repo>",
            None,
        ),
        (
            &[".", "--unknown"][..],
            "error: unknown option: --unknown",
            Some("error: invalid source: unknown option"),
        ),
        (&[missing_arg][..], "error: ", None),
    ] {
        let output = run(args);
        assert_eq!(output.status.code(), Some(1), "args: {args:?}, {output:?}");
        assert!(output.stdout.is_empty(), "args: {args:?}, {output:?}");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            stderr.contains(expected_stderr),
            "args: {args:?}, stderr: {stderr}"
        );
        if let Some(forbidden) = forbidden_stderr {
            assert!(
                !stderr.contains(forbidden),
                "args: {args:?}, stderr: {stderr}"
            );
        }
    }
}

#[test]
fn default_file_and_dash_stdout_outputs_match() -> Result<(), Box<dyn Error>> {
    let root = TempDirGuard::new("default_and_stdout")?;
    fs::write(root.join("visible.txt"), "visible")?;

    let dash_output = run_in(&root, [".", "--output", "-"]);

    assert!(dash_output.status.success(), "output: {dash_output:?}");
    let dash_stdout = String::from_utf8_lossy(&dash_output.stdout);
    assert!(
        dash_stdout.contains("FILE: visible.txt"),
        "stdout: {dash_stdout}"
    );
    assert!(!dash_stdout.contains("Wrote"), "stdout: {dash_stdout}");
    let dash_stderr = String::from_utf8_lossy(&dash_output.stderr);
    assert!(
        dash_stderr.contains("Wrote to stdout (1 file, 0 skipped, ~"),
        "stderr: {dash_stderr}"
    );

    assert!(!root.join("digest.txt").exists(), "no output file expected");

    let file_output = run_in(&root, ["."]);

    assert!(file_output.status.success(), "output: {file_output:?}");
    assert!(root.join("digest.txt").is_file());
    // File mode reports its summary on stdout; stream mode uses stderr.
    let file_stdout = String::from_utf8_lossy(&file_output.stdout);
    assert!(
        file_stdout.contains("Wrote digest.txt (1 file, 0 skipped, ~"),
        "stdout: {file_stdout}"
    );
    assert_eq!(fs::read(root.join("digest.txt"))?, dash_output.stdout);

    fs::create_dir_all(root.join("sub/nested"))?;
    fs::write(root.join(".gitignore"), "*.log\n")?;
    fs::write(root.join("sub/nested/keep.txt"), "scoped")?;
    fs::write(root.join("sub/nested/drop.log"), "ignored")?;
    let scoped = run_in(&root, [".", "-p", "sub/nested", "--output", "-"]);
    assert!(scoped.status.success(), "output: {scoped:?}");
    let scoped_stdout = String::from_utf8_lossy(&scoped.stdout);
    assert!(scoped_stdout.contains("Subpath: sub/nested\n"));
    assert!(scoped_stdout.contains("FILE: keep.txt"));
    assert!(!scoped_stdout.contains("drop.log"));
    assert!(!scoped_stdout.contains("visible.txt"));
    Ok(())
}

#[cfg(unix)]
#[test]
fn url_like_local_source_requires_an_explicit_path() -> Result<(), Box<dyn Error>> {
    use std::os::unix::ffi::OsStrExt;

    let root = TempDirGuard::new("url_like_local_source")?;
    let suffixes: &[&[u8]] = &[
        b"repo",
        // APFS does not allow non-UTF-8 filenames.
        #[cfg(not(target_os = "macos"))]
        b"repo\xff",
    ];
    for &suffix in suffixes {
        let source = [b"cache://", suffix].concat();
        let explicit_source = [b"./", source.as_slice()].concat();
        let source = OsStr::from_bytes(&source);
        let explicit_source = OsStr::from_bytes(&explicit_source);
        let directory = root.join(explicit_source);
        fs::create_dir_all(&directory)?;
        fs::write(directory.join("visible.txt"), "visible")?;

        let ambiguous = run_in(&root, [source, OsStr::new("--output"), OsStr::new("-")]);
        assert_eq!(
            ambiguous.status.code(),
            Some(1),
            "{source:?}: {ambiguous:?}"
        );
        assert!(String::from_utf8_lossy(&ambiguous.stderr).contains("unsupported source"));

        let explicit = run_in(
            &root,
            [explicit_source, OsStr::new("--output"), OsStr::new("-")],
        );
        assert!(
            explicit.status.success(),
            "{explicit_source:?}: {explicit:?}"
        );
        assert!(String::from_utf8_lossy(&explicit.stdout).contains("FILE: visible.txt"));
    }
    Ok(())
}

#[cfg(all(unix, not(target_os = "macos")))]
#[test]
fn accepts_non_utf8_local_source_and_output_paths() -> Result<(), Box<dyn Error>> {
    use std::ffi::OsString;
    use std::os::unix::ffi::OsStringExt;

    let parent = TempDirGuard::new("non_utf8")?;
    let source = parent.join(OsString::from_vec(b"source-\xff".to_vec()));
    let output_path = source.join("digest.txt");
    fs::create_dir_all(&source)?;
    fs::write(source.join("visible.txt"), "visible")?;

    let output = run([
        source.as_os_str(),
        OsStr::new("--output"),
        output_path.as_os_str(),
    ]);

    assert!(output.status.success(), "output: {output:?}");
    assert!(output_path.is_file());
    Ok(())
}

#[cfg(unix)]
#[test]
fn help_after_non_utf8_source_exits_successfully() {
    use std::ffi::OsString;
    use std::os::unix::ffi::OsStringExt;

    let source = OsString::from_vec(b"source-\xff".to_vec());
    let output = run([source.as_os_str(), OsStr::new("--help")]);

    assert!(output.status.success(), "output: {output:?}");
    assert_eq!(
        String::from_utf8_lossy(&output.stdout).trim(),
        "Usage: codefeed <SOURCE> [--output <PATH|->] [--ref <REF>] [--path <SUBPATH>] [--format <text|xml>] [--exclude <PATTERN>]..."
    );
    assert!(output.stderr.is_empty(), "output: {output:?}");
}

#[test]
fn text_and_xml_stdout_bytes_are_stable() -> Result<(), Box<dyn Error>> {
    let temp = TempDirGuard::new("golden")?;
    let root = temp.join("fixture");
    fs::create_dir_all(root.join("src/nested/deep"))?;
    fs::create_dir_all(root.join("bin"))?;
    fs::write(root.join("README.md"), "# fixture\n")?;
    fs::write(root.join("src/lib.rs"), "pub fn lib() {}\n")?;
    fs::write(root.join("src/nested/deep/mod.rs"), "pub mod deep;\n")?;
    fs::write(root.join("bin/tool.bin"), [0u8, 1, 2])?;
    fs::write(root.join(".hidden"), "secret\n")?;
    fs::write(root.join("Cargo.lock"), "[lockfile]\n")?;
    let root = root.to_str().expect("UTF-8 temp path");

    let expected_text = r"Repository: fixture
Files: 3
Skipped: 1

Directory structure:
├── README.md
└── src/
    ├── lib.rs
    └── nested/
        └── deep/
            └── mod.rs

Files:

==================================================
FILE: README.md
==================================================

# fixture

==================================================
FILE: src/lib.rs
==================================================

pub fn lib() {}

==================================================
FILE: src/nested/deep/mod.rs
==================================================

pub mod deep;

";
    let text = run([root, "-o", "-", "-f", "text"]);
    assert!(text.status.success(), "output: {text:?}");
    assert_eq!(text.stdout, expected_text.as_bytes());

    let expected_xml = r#"<repository name="fixture">
<directory_structure>
├── README.md
└── src/
    ├── lib.rs
    └── nested/
        └── deep/
            └── mod.rs
</directory_structure>
<files>
<file path="README.md">
# fixture
</file>
<file path="src/lib.rs">
pub fn lib() {}
</file>
<file path="src/nested/deep/mod.rs">
pub mod deep;
</file>
</files>
</repository>
"#;
    let xml = run([root, "-o", "-", "-f", "xml"]);
    assert!(xml.status.success(), "output: {xml:?}");
    assert_eq!(xml.stdout, expected_xml.as_bytes());
    Ok(())
}

#[test]
fn closed_output_pipes_do_not_panic() {
    let fixture = TempDirGuard::new("closed_pipe").expect("create CLI fixture directory");
    fs::write(fixture.join("a.txt"), "hello\n").expect("fixture should be written");
    let fixture_arg = fixture.to_str().expect("temp path should be UTF-8");

    // The read ends are dropped before spawn, so every child write sees a broken pipe.
    let cases: [(&[&str], i32); 2] = [(&[fixture_arg, "-o", "-"], 0), (&["--bogus"], 1)];
    for (args, expected_code) in cases {
        let (stdout_reader, stdout_writer) = io::pipe().expect("stdout pipe");
        let (stderr_reader, stderr_writer) = io::pipe().expect("stderr pipe");
        drop(stdout_reader);
        drop(stderr_reader);
        let status = Command::new(env!("CARGO_BIN_EXE_codefeed"))
            .args(args)
            .stdout(Stdio::from(stdout_writer))
            .stderr(Stdio::from(stderr_writer))
            .status()
            .expect("CLI process should run");
        assert_eq!(status.code(), Some(expected_code), "args={args:?}");
    }
}
