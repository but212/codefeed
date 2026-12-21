#!/usr/bin/env bash
# Runs all Kani proof harnesses in this repository.
#
# Kani does not support native Windows builds. On Windows (Git Bash / MSYS / Cygwin),
# this script re-executes itself inside WSL so verification uses the Linux toolchain.
set -euo pipefail

case "$(uname -s)" in
  MINGW* | MSYS* | CYGWIN*)
    if ! command -v wsl.exe >/dev/null 2>&1 || ! command -v cygpath >/dev/null 2>&1; then
      echo "error: Kani cannot run natively on Windows." >&2
      echo "Install WSL (with Git Bash/MSYS for cygpath) and run: wsl bash scripts/verify-kani.sh" >&2
      exit 1
    fi
    win_pwd="$(cygpath -w "$PWD")"
    exec wsl.exe bash -lc 'cd "$(wslpath "$1")" && shift && bash scripts/verify-kani.sh "$@"' _ "$win_pwd" "$@"
    ;;
esac

if ! command -v cargo-kani >/dev/null 2>&1; then
  echo "error: cargo-kani not found; install with: cargo install --locked kani-verifier" >&2
  exit 1
fi

exec cargo kani "$@"
