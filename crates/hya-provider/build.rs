//! Hash the normalized provider ABI sources once at build time, so a cdylib
//! carries the 32-byte digest input instead of the source text.

use std::io::Write as _;

use sha2::{Digest as _, Sha256};

const ABI_SOURCES: [&str; 5] = [
    "src/lib.rs",
    "src/kinds.rs",
    "src/oauth.rs",
    "src/catalog_discovery.rs",
    "src/compat.rs",
];

fn main() -> std::io::Result<()> {
    let mut hash = Sha256::new();
    for source in ABI_SOURCES {
        println!("cargo:rerun-if-changed={source}");
        hash.update(source.as_bytes());
        hash.update([0]);
        let raw = std::fs::read(source)?;
        hash.update(normalize_abi_source(&raw));
        hash.update([0xff]);
    }
    let digest = hash.finalize();
    let out = std::path::PathBuf::from(
        std::env::var_os("OUT_DIR").ok_or_else(|| std::io::Error::other("OUT_DIR is not set"))?,
    );
    let mut file = std::fs::File::create(out.join("native_abi_digest.rs"))?;
    write!(file, "{:?}", digest.as_slice())
}

// Mirrors `hya_proto::abi_norm::normalize_abi_source`; verified for exact
// equivalence by `compat::tests::provider_abi_digest_matches_canonical_proto_normalizer`.
fn normalize_abi_source(src: &[u8]) -> Vec<u8> {
    let tokens = tokenize(src);
    let mut out = Vec::with_capacity(src.len() / 2);
    let mut index = 0;
    while index < tokens.len() {
        if let Some(after_attr) = match_cfg_test_attr(&tokens, index) {
            index = skip_cfg_test_item(&tokens, after_attr);
            continue;
        }
        if !out.is_empty() {
            out.push(0x1f);
        }
        out.extend_from_slice(tokens[index]);
        index += 1;
    }
    out
}

fn tokenize(src: &[u8]) -> Vec<&[u8]> {
    let mut tokens = Vec::new();
    let mut i = 0;
    let len = src.len();
    while i < len {
        let byte = src[i];
        if byte.is_ascii_whitespace() {
            i += 1;
            continue;
        }
        if byte == b'/' && i + 1 < len && src[i + 1] == b'/' {
            i += 2;
            while i < len && src[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        if byte == b'/' && i + 1 < len && src[i + 1] == b'*' {
            i = skip_block_comment(src, i + 2);
            continue;
        }
        if let Some(end) = scan_raw_string(src, i) {
            tokens.push(&src[i..end]);
            i = end;
            continue;
        }
        if (byte == b'b' || byte == b'c') && i + 1 < len && src[i + 1] == b'"' {
            let end = scan_quoted(src, i + 2, b'"');
            tokens.push(&src[i..end]);
            i = end;
            continue;
        }
        if byte == b'b' && i + 1 < len && src[i + 1] == b'\'' {
            let end = scan_quoted(src, i + 2, b'\'');
            tokens.push(&src[i..end]);
            i = end;
            continue;
        }
        if byte == b'"' {
            let end = scan_quoted(src, i + 1, b'"');
            tokens.push(&src[i..end]);
            i = end;
            continue;
        }
        if byte == b'\'' {
            if let Some(end) = scan_char_literal(src, i) {
                tokens.push(&src[i..end]);
                i = end;
                continue;
            }
            let start = i;
            i += 1;
            while i < len && is_ident_continue(src[i]) {
                i += 1;
            }
            tokens.push(&src[start..i]);
            continue;
        }
        if is_ident_start(byte) {
            let start = i;
            i += 1;
            while i < len && is_ident_continue(src[i]) {
                i += 1;
            }
            tokens.push(&src[start..i]);
            continue;
        }
        if byte.is_ascii_digit() {
            let start = i;
            i += 1;
            while i < len && (src[i].is_ascii_alphanumeric() || src[i] == b'_') {
                i += 1;
            }
            tokens.push(&src[start..i]);
            continue;
        }
        tokens.push(&src[i..=i]);
        i += 1;
    }
    tokens
}

fn skip_block_comment(src: &[u8], mut i: usize) -> usize {
    let mut depth = 1usize;
    let len = src.len();
    while i < len && depth > 0 {
        if src[i] == b'/' && i + 1 < len && src[i + 1] == b'*' {
            depth += 1;
            i += 2;
        } else if src[i] == b'*' && i + 1 < len && src[i + 1] == b'/' {
            depth -= 1;
            i += 2;
        } else {
            i += 1;
        }
    }
    i
}

fn scan_raw_string(src: &[u8], start: usize) -> Option<usize> {
    let len = src.len();
    let mut i = start;
    if i < len && (src[i] == b'b' || src[i] == b'c') {
        i += 1;
    }
    if i >= len || src[i] != b'r' {
        return None;
    }
    i += 1;
    let mut hashes = 0usize;
    while i < len && src[i] == b'#' {
        hashes += 1;
        i += 1;
    }
    if i >= len || src[i] != b'"' {
        return None;
    }
    i += 1;
    while i < len {
        if src[i] == b'"' {
            let mut matched = 0usize;
            while matched < hashes && i + 1 + matched < len && src[i + 1 + matched] == b'#' {
                matched += 1;
            }
            if matched == hashes {
                return Some(i + 1 + hashes);
            }
        }
        i += 1;
    }
    Some(len)
}

fn scan_quoted(src: &[u8], mut i: usize, quote: u8) -> usize {
    let len = src.len();
    while i < len {
        if src[i] == b'\\' {
            i = (i + 2).min(len);
        } else if src[i] == quote {
            return i + 1;
        } else {
            i += 1;
        }
    }
    len
}

fn scan_char_literal(src: &[u8], start: usize) -> Option<usize> {
    let len = src.len();
    let mut i = start + 1;
    if i >= len {
        return None;
    }
    if src[i] == b'\\' {
        let end = scan_quoted(src, i, b'\'');
        return (end > i && src.get(end - 1) == Some(&b'\'')).then_some(end);
    }
    let first = src[i];
    let width = if first < 0x80 {
        1
    } else if first & 0xE0 == 0xC0 {
        2
    } else if first & 0xF0 == 0xE0 {
        3
    } else if first & 0xF8 == 0xF0 {
        4
    } else {
        return None;
    };
    i += width;
    if i < len && src[i] == b'\'' {
        Some(i + 1)
    } else {
        None
    }
}

fn is_ident_start(byte: u8) -> bool {
    byte.is_ascii_alphabetic() || byte == b'_' || byte >= 0x80
}

fn is_ident_continue(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || byte == b'_' || byte >= 0x80
}

fn match_cfg_test_attr(tokens: &[&[u8]], start: usize) -> Option<usize> {
    if start + 7 > tokens.len() {
        return None;
    }
    if tokens[start] == b"#"
        && tokens[start + 1] == b"["
        && tokens[start + 2] == b"cfg"
        && tokens[start + 3] == b"("
        && tokens[start + 4] == b"test"
        && tokens[start + 5] == b")"
        && tokens[start + 6] == b"]"
    {
        Some(start + 7)
    } else {
        None
    }
}

fn skip_cfg_test_item(tokens: &[&[u8]], mut index: usize) -> usize {
    while index + 1 < tokens.len() && tokens[index] == b"#" && tokens[index + 1] == b"[" {
        index = skip_balanced(tokens, index + 1, b"[", b"]");
    }
    let mut paren = 0usize;
    let mut bracket = 0usize;
    while index < tokens.len() {
        match tokens[index] {
            b"(" => {
                paren += 1;
                index += 1;
            }
            b")" => {
                paren = paren.saturating_sub(1);
                index += 1;
            }
            b"[" => {
                bracket += 1;
                index += 1;
            }
            b"]" => {
                bracket = bracket.saturating_sub(1);
                index += 1;
            }
            b";" if paren == 0 && bracket == 0 => {
                return index + 1;
            }
            b"{" if paren == 0 && bracket == 0 => {
                return skip_balanced(tokens, index, b"{", b"}");
            }
            _ => {
                index += 1;
            }
        }
    }
    index
}

fn skip_balanced(tokens: &[&[u8]], start: usize, open: &[u8], close: &[u8]) -> usize {
    let mut depth = 0usize;
    let mut i = start;
    while i < tokens.len() {
        if tokens[i] == open {
            depth += 1;
        } else if tokens[i] == close {
            depth = depth.saturating_sub(1);
            if depth == 0 {
                return i + 1;
            }
        }
        i += 1;
    }
    i
}
