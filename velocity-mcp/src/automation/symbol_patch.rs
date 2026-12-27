//! Symbol-anchored Rust patching and LLM truncation detection.
//!
//! Iterative whole-file regeneration degrades sharply on late turns as modules grow
//! (e.g. `unit_tests` and `hardening` turns hitting output token limits or dropping
//! existing structs/imports). These helpers detect truncated responses early and
//! replace only the targeted brace-balanced symbol span (or append new items).

/// Returns `true` when an LLM response appears truncated — either via an explicit
/// provider `finish_reason` (`"length"` / `"max_tokens"`), an odd number of markdown
/// code fences, or unbalanced `{` / `}` braces outside strings and comments.
pub fn detect_truncated_output(raw: &str, finish_reason: Option<&str>) -> bool {
    if matches!(finish_reason, Some("length") | Some("max_tokens")) {
        return true;
    }

    let fence_count = raw.matches("```").count();
    if !fence_count.is_multiple_of(2) {
        return true;
    }

    let code = extract_fenced_rust(raw).unwrap_or(raw);
    brace_balance(code) != 0
}

fn extract_fenced_rust(raw: &str) -> Option<&str> {
    let start = raw
        .find("```rust")
        .map(|i| i + 7)
        .or_else(|| raw.find("```").map(|i| i + 3))?;
    let rest = &raw[start..];
    let body = if let Some(nl) = rest.find('\n') {
        &rest[nl + 1..]
    } else {
        rest
    };
    let end = body.find("```")?;
    Some(body[..end].trim())
}

fn brace_balance(src: &str) -> i32 {
    let bytes = src.as_bytes();
    let mut i = 0;
    let mut depth = 0i32;
    let mut in_line_comment = false;
    let mut in_block_comment = false;
    let mut in_string = false;

    while i < bytes.len() {
        let b = bytes[i];
        let next = bytes.get(i + 1).copied();

        if in_line_comment {
            if b == b'\n' {
                in_line_comment = false;
            }
            i += 1;
            continue;
        }
        if in_block_comment {
            if b == b'*' && next == Some(b'/') {
                in_block_comment = false;
                i += 2;
            } else {
                i += 1;
            }
            continue;
        }
        if in_string {
            if b == b'\\' {
                i += 2;
                continue;
            }
            if b == b'"' {
                in_string = false;
            }
            i += 1;
            continue;
        }

        if b == b'/' && next == Some(b'/') {
            in_line_comment = true;
            i += 2;
            continue;
        }
        if b == b'/' && next == Some(b'*') {
            in_block_comment = true;
            i += 2;
            continue;
        }
        if b == b'"' {
            in_string = true;
            i += 1;
            continue;
        }
        if b == b'\'' && i + 2 < bytes.len() {
            // Skip char literal like '{' or '}' or '\''
            if bytes[i + 1] == b'\\' && i + 3 < bytes.len() && bytes[i + 3] == b'\'' {
                i += 4;
                continue;
            }
            if bytes[i + 2] == b'\'' {
                i += 3;
                continue;
            }
        }
        if b == b'{' {
            depth += 1;
        } else if b == b'}' {
            depth -= 1;
        }
        i += 1;
    }
    depth
}

/// Replace only the brace-balanced item span matching `symbol_name` inside `source`,
/// preserving all surrounding imports, structs, and functions untouched. If the
/// symbol does not yet exist in `source`, cleanly appends `replacement`.
pub fn apply_symbol_patch(
    source: &str,
    symbol_name: &str,
    replacement: &str,
) -> Result<String, String> {
    if symbol_name.trim().is_empty() {
        return Err("symbol_name cannot be empty".to_string());
    }
    let clean_repl = replacement.trim();
    if let Some((start, end)) = find_symbol_span(source, symbol_name) {
        let mut out = String::with_capacity(source.len() + clean_repl.len());
        out.push_str(&source[..start]);
        out.push_str(clean_repl);
        out.push_str(&source[end..]);
        Ok(out)
    } else if source.trim().is_empty() {
        Ok(format!("{clean_repl}\n"))
    } else {
        Ok(format!("{}\n\n{clean_repl}\n", source.trim_end()))
    }
}

fn find_symbol_span(source: &str, symbol_name: &str) -> Option<(usize, usize)> {
    let lines: Vec<&str> = source.split_inclusive('\n').collect();
    let mut offsets: Vec<usize> = Vec::with_capacity(lines.len());
    let mut pos = 0;
    for line in &lines {
        offsets.push(pos);
        pos += line.len();
    }

    let mut match_line_idx = None;
    for (idx, line) in lines.iter().enumerate() {
        if line_declares_symbol(line.trim(), symbol_name) {
            match_line_idx = Some(idx);
            break;
        }
    }
    let decl_idx = match_line_idx?;

    // Include immediately preceding attributes (#[...]) and doc comments (///).
    let mut start_idx = decl_idx;
    while start_idx > 0 {
        let prev = lines[start_idx - 1].trim();
        if prev.starts_with("///") || prev.starts_with("#[") {
            start_idx -= 1;
        } else {
            break;
        }
    }
    let start_byte = offsets[start_idx];

    // Walk forward from decl_idx tracking braces until the item closes.
    let bytes = source.as_bytes();
    let mut i = offsets[decl_idx];
    let mut saw_open = false;
    let mut depth = 0i32;
    let mut in_line_comment = false;
    let mut in_block_comment = false;
    let mut in_string = false;

    while i < bytes.len() {
        let b = bytes[i];
        let next = bytes.get(i + 1).copied();

        if in_line_comment {
            if b == b'\n' {
                in_line_comment = false;
            }
            i += 1;
            continue;
        }
        if in_block_comment {
            if b == b'*' && next == Some(b'/') {
                in_block_comment = false;
                i += 2;
            } else {
                i += 1;
            }
            continue;
        }
        if in_string {
            if b == b'\\' {
                i += 2;
                continue;
            }
            if b == b'"' {
                in_string = false;
            }
            i += 1;
            continue;
        }
        if b == b'/' && next == Some(b'/') {
            in_line_comment = true;
            i += 2;
            continue;
        }
        if b == b'/' && next == Some(b'*') {
            in_block_comment = true;
            i += 2;
            continue;
        }
        if b == b'"' {
            in_string = true;
            i += 1;
            continue;
        }
        if b == b'{' {
            saw_open = true;
            depth += 1;
        } else if b == b'}' && saw_open {
            depth -= 1;
            if depth == 0 {
                return Some((start_byte, i + 1));
            }
        } else if b == b';' && !saw_open {
            return Some((start_byte, i + 1));
        }
        i += 1;
    }
    None
}

fn line_declares_symbol(trimmed: &str, target: &str) -> bool {
    let prefixes = [
        "pub async fn ",
        "pub fn ",
        "async fn ",
        "fn ",
        "pub struct ",
        "struct ",
        "pub enum ",
        "enum ",
        "pub mod ",
        "mod ",
        "impl ",
    ];
    for prefix in prefixes {
        if let Some(rest) = trimmed.strip_prefix(prefix) {
            let rest = if prefix == "impl " {
                rest.split_whitespace().last().unwrap_or(rest)
            } else {
                rest
            };
            let ident: String = rest
                .chars()
                .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
                .collect();
            if ident == target {
                return true;
            }
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_finish_reason_length_and_unclosed_braces() {
        let complete = "```rust\npub fn ok() -> i32 { 1 }\n```";
        assert!(!detect_truncated_output(complete, Some("stop")));
        assert!(detect_truncated_output(complete, Some("length")));
        assert!(detect_truncated_output(complete, Some("max_tokens")));

        let odd_fence = "```rust\npub fn cut() -> i32 { 1 }";
        assert!(detect_truncated_output(odd_fence, Some("stop")));

        let unclosed_brace = "```rust\npub fn cut() -> i32 {\n    let x = 1;\n```";
        assert!(detect_truncated_output(unclosed_brace, Some("stop")));

        // Braces inside strings must not trigger false truncation.
        let string_brace = "```rust\npub fn msg() -> &'static str { \"{\" }\n```";
        assert!(!detect_truncated_output(string_brace, Some("stop")));
    }

    #[test]
    fn replaces_single_function_preserving_other_items() {
        let src = r#"pub struct BoxSize {
    pub w: i32,
}

/// Old doc
pub fn compute_box_width(w: i32, p: i32) -> i32 {
    w + p * 2
}

pub fn keep_me() -> i32 {
    42
}
"#;
        let patched = apply_symbol_patch(
            src,
            "compute_box_width",
            "/// New border-box doc\npub fn compute_box_width(w: i32, p: i32) -> i32 {\n    w.max(p * 2)\n}",
        )
        .unwrap();

        assert!(patched.contains("pub struct BoxSize"));
        assert!(patched.contains("pub fn keep_me() -> i32"));
        assert!(patched.contains("/// New border-box doc"));
        assert!(patched.contains("w.max(p * 2)"));
        assert!(!patched.contains("/// Old doc"));
    }

    #[test]
    fn appends_unit_test_module_without_touching_existing_code() {
        let src = "pub fn add(a: i32, b: i32) -> i32 { a + b }\n";
        let tests = "#[cfg(test)]\nmod tests {\n    use super::*;\n    #[test]\n    fn it_works() { assert_eq!(add(2, 3), 5); }\n}";
        let patched = apply_symbol_patch(src, "tests", tests).unwrap();
        assert!(patched.starts_with(src.trim_end()));
        assert!(patched.contains("fn it_works()"));
    }
}
