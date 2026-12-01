//! Command-line binary entry point for codefeed.

#![forbid(unsafe_code)]
#![cfg_attr(not(test), warn(clippy::wildcard_imports))]

use std::env::args_os;
use std::process;

fn main() {
    process::exit(codefeed::cli::run_cli(args_os()));
}
