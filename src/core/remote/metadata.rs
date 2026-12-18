//! Pure JSON metadata extraction for remote repository responses.

use crate::core::error::DomainError;
use crate::core::source::GitRef;

/// Extracts and validates the top-level `"default_branch"` string from a repository JSON response.
///
/// # Errors
///
/// Returns [`DomainError::InvalidMetadata`] if `bytes` is not a valid UTF-8 JSON object,
/// lacks a top-level string `"default_branch"`, or its value is not a valid [`GitRef`].
pub(crate) fn parse_default_branch(bytes: &[u8]) -> Result<GitRef, DomainError> {
    let invalid = || DomainError::invalid_metadata("invalid repository metadata JSON");
    let text = std::str::from_utf8(bytes).map_err(|_| invalid())?;
    let mut rest = text.trim_ascii_start();
    rest = rest
        .strip_prefix('{')
        .ok_or_else(invalid)?
        .trim_ascii_start();
    if rest.starts_with('}') {
        return Err(DomainError::invalid_metadata(
            "missing default_branch in repository metadata",
        ));
    }

    let mut found: Option<GitRef> = None;
    loop {
        let (key, after_key) = parse_json_string(rest).ok_or_else(invalid)?;
        rest = after_key
            .trim_ascii_start()
            .strip_prefix(':')
            .ok_or_else(invalid)?
            .trim_ascii_start();

        if key == "default_branch" {
            let (branch, after_val) = parse_json_string(rest).ok_or_else(invalid)?;
            found = Some(GitRef::new(branch).map_err(|_| {
                DomainError::invalid_metadata("invalid default_branch in repository metadata")
            })?);
            rest = after_val.trim_ascii_start();
        } else {
            rest = skip_json_value(rest)
                .ok_or_else(invalid)?
                .trim_ascii_start();
        }

        if let Some(next) = rest.strip_prefix(',') {
            rest = next.trim_ascii_start();
        } else if let Some(after_obj) = rest.strip_prefix('}') {
            if !after_obj.trim_ascii().is_empty() {
                return Err(invalid());
            }
            return found.ok_or_else(|| {
                DomainError::invalid_metadata("missing default_branch in repository metadata")
            });
        } else {
            return Err(invalid());
        }
    }
}

fn parse_json_string(input: &str) -> Option<(String, &str)> {
    let mut chars = input.strip_prefix('"')?.char_indices();
    let mut out = String::new();
    while let Some((idx, ch)) = chars.next() {
        match ch {
            '"' => return Some((out, &input[1 + idx + 1..])),
            '\\' => {
                let (_, esc) = chars.next()?;
                match esc {
                    '"' | '\\' | '/' => out.push(esc),
                    'b' => out.push('\u{0008}'),
                    'f' => out.push('\u{000C}'),
                    'n' => out.push('\n'),
                    'r' => out.push('\r'),
                    't' => out.push('\t'),
                    'u' => {
                        let code = parse_hex4(&mut chars)?;
                        if (0xD800..=0xDBFF).contains(&code) {
                            let (_, b) = chars.next()?;
                            let (_, u) = chars.next()?;
                            if b != '\\' || u != 'u' {
                                return None;
                            }
                            let low = parse_hex4(&mut chars)?;
                            if !(0xDC00..=0xDFFF).contains(&low) {
                                return None;
                            }
                            let cp = 0x1_0000
                                + (((u32::from(code) - 0xD800) << 10) | (u32::from(low) - 0xDC00));
                            out.push(char::from_u32(cp)?);
                        } else {
                            out.push(char::from_u32(u32::from(code))?);
                        }
                    }
                    _ => return None,
                }
            }
            c if (c as u32) < 0x20 => return None,
            c => out.push(c),
        }
    }
    None
}

fn parse_hex4(chars: &mut std::str::CharIndices<'_>) -> Option<u16> {
    let mut val = 0_u16;
    for _ in 0..4 {
        let (_, ch) = chars.next()?;
        let digit = ch.to_digit(16)?;
        val = (val << 4) | u16::try_from(digit).ok()?;
    }
    Some(val)
}

fn skip_json_value(input: &str) -> Option<&str> {
    let first = input.as_bytes().first()?;
    match first {
        b'"' => {
            let (_, rest) = parse_json_string(input)?;
            Some(rest)
        }
        b'{' | b'[' => {
            let mut depth = 0_usize;
            let mut idx = 0_usize;
            let bytes = input.as_bytes();
            while idx < bytes.len() {
                match bytes[idx] {
                    b'"' => {
                        let (_, rest) = parse_json_string(&input[idx..])?;
                        idx = input.len() - rest.len();
                    }
                    b'{' | b'[' => {
                        depth += 1;
                        idx += 1;
                    }
                    b'}' | b']' => {
                        depth = depth.checked_sub(1)?;
                        idx += 1;
                        if depth == 0 {
                            return Some(&input[idx..]);
                        }
                    }
                    _ => idx += 1,
                }
            }
            None
        }
        _ => {
            let end = input
                .find([',', '}', ']', ' ', '\t', '\r', '\n'])
                .unwrap_or(input.len());
            (end > 0).then(|| &input[end..])
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_codeberg_default_branch_from_repository_json() {
        assert_eq!(
            &*parse_default_branch(br#"{"id":1,"default_branch":"main"}"#).unwrap(),
            "main"
        );
        assert_eq!(
            &*parse_default_branch(
                br#"{"nested":{"default_branch":"ignored","arr":[1,{"k":"}"}]},"default_branch":"trunk\/v1"}"#
            )
            .unwrap(),
            "trunk/v1"
        );
        assert_eq!(
            &*parse_default_branch(br#"{"default_branch":"rel\u002Fv2"}"#).unwrap(),
            "rel/v2"
        );
        for bad in [
            b"" as &[u8],
            b"{}",
            br#"{"nested":{"default_branch":"main"}}"#,
            br#"{"default_branch":null}"#,
            br#"{"default_branch":""}"#,
            br#"{"default_branch":".."}"#,
            br#"{"default_branch":"main""#,
        ] {
            assert!(
                matches!(
                    parse_default_branch(bad),
                    Err(DomainError::InvalidMetadata(_))
                ),
                "expected invalid metadata for: {}",
                String::from_utf8_lossy(bad)
            );
        }
    }
}
