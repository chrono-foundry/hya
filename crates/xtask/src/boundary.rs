//! Core/bundle boundary guard (ADR-0040), run by `cargo test -p xtask`.
//!
//! Core source must not name a bundle domain word in an identifier (comments
//! and string literals do not count), and no ring may depend on an outer ring.
//! Both rules read `crates/xtask/boundary.toml` and allow no exceptions.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::str::FromStr as _;

use anyhow::Context as _;
use proc_macro2::{Delimiter, TokenStream, TokenTree};
use serde::Deserialize;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Config {
    scan: Scan,
    identifiers: Identifiers,
    rings: crate::rings::Rings,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Scan {
    roots: Vec<String>,
    #[serde(default)]
    exclude: Vec<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Identifiers {
    deny: Vec<String>,
    #[serde(default)]
    exempt: Vec<String>,
}

/// Source file → denied words it names.
fn identifier_findings(
    root: &Path,
    config: &Config,
) -> anyhow::Result<BTreeMap<String, BTreeSet<String>>> {
    let mut findings = BTreeMap::new();
    let deny: Vec<Vec<String>> = config.identifiers.deny.iter().map(|d| words(d)).collect();
    for file in source_files(root, &config.scan)? {
        let path = relative(root, &file);
        let text = std::fs::read_to_string(&file).with_context(|| format!("read {path}"))?;
        let identifiers = if path.ends_with(".rs") {
            rust_identifiers(&text).with_context(|| format!("tokenize {path}"))?
        } else {
            c_like_identifiers(&text)
        };
        let mut hits = BTreeSet::new();
        for (qualifier, ident) in identifiers {
            if exempt(
                &config.identifiers.exempt,
                &path,
                qualifier.as_deref(),
                &ident,
            ) {
                continue;
            }
            let ident_words = words(&ident);
            for (name, word_seq) in config.identifiers.deny.iter().zip(&deny) {
                if contains_run(&ident_words, word_seq) {
                    hits.insert(name.clone());
                }
            }
        }
        if !hits.is_empty() {
            findings.insert(path, hits);
        }
    }
    Ok(findings)
}

fn exempt(exempt: &[String], file_path: &str, qualifier: Option<&str>, ident: &str) -> bool {
    exempt.iter().any(|entry| match entry.rsplit_once("::") {
        Some((scope, name)) if scope.contains('/') => {
            name == ident && (file_path == scope || file_path.starts_with(scope))
        }
        Some((path, name)) => name == ident && qualifier == Some(path),
        None => entry == ident,
    })
}

fn relative(root: &Path, path: &Path) -> String {
    path.strip_prefix(root)
        .unwrap_or(path)
        .to_string_lossy()
        .replace('\\', "/")
}

fn source_files(root: &Path, scan: &Scan) -> anyhow::Result<Vec<PathBuf>> {
    let excluded: Vec<PathBuf> = scan.exclude.iter().map(|e| root.join(e)).collect();
    let mut files = Vec::new();
    for scan_root in &scan.roots {
        let entry = root.join(scan_root);
        let include = |path: &Path| {
            let source = path
                .extension()
                .is_some_and(|ext| ["rs", "ts", "tsx", "proto", "h"].iter().any(|e| ext == *e));
            source
                && !excluded.iter().any(|e| path.starts_with(e))
                && !is_test_or_generated(path.strip_prefix(root).unwrap_or(path))
        };
        if entry.is_file() {
            files.extend(include(&entry).then_some(entry));
        } else {
            files.extend(walk(&entry, &include)?);
        }
    }
    files.sort();
    files.dedup();
    Ok(files)
}

/// Tests, fixtures, and generated code are not core production source.
fn is_test_or_generated(path: &Path) -> bool {
    let components: Vec<_> = path
        .components()
        .map(|c| c.as_os_str().to_string_lossy().into_owned())
        .collect();
    if components.iter().any(|c| {
        matches!(
            c.as_str(),
            "tests"
                | "test"
                | "benches"
                | "examples"
                | "fixtures"
                | "gen"
                | "target"
                | "e2e"
                | "tui-exp"
        )
    }) {
        return true;
    }
    let name = components.last().map_or("", String::as_str);
    name == "tests.rs"
        || name.ends_with("_tests.rs")
        || name.ends_with(".test.ts")
        || name.ends_with(".test.tsx")
        || name.ends_with(".spec.ts")
        || name.ends_with(".spec.tsx")
        || name.ends_with(".gen.ts")
        || name.ends_with(".generated.ts")
}

fn walk(dir: &Path, include: &dyn Fn(&Path) -> bool) -> anyhow::Result<Vec<PathBuf>> {
    let mut out = Vec::new();
    if !dir.exists() {
        return Ok(out);
    }
    let mut stack = vec![dir.to_path_buf()];
    while let Some(dir) = stack.pop() {
        for entry in std::fs::read_dir(&dir).with_context(|| format!("read {}", dir.display()))? {
            let entry = entry?;
            let path = entry.path();
            let name = entry.file_name();
            if entry.file_type()?.is_dir() {
                if name != "target" && name != "node_modules" && name != ".git" {
                    stack.push(path);
                }
            } else if include(&path) {
                out.push(path);
            }
        }
    }
    Ok(out)
}

/// Split an identifier into lowercase words at `_` and camelCase boundaries.
fn words(ident: &str) -> Vec<String> {
    let mut out = Vec::new();
    for part in ident.split('_').filter(|p| !p.is_empty()) {
        let chars: Vec<char> = part.chars().collect();
        let mut word = String::new();
        for (i, &c) in chars.iter().enumerate() {
            let boundary = c.is_uppercase()
                && !word.is_empty()
                && (chars[i - 1].is_lowercase()
                    || chars[i - 1].is_ascii_digit()
                    || chars.get(i + 1).is_some_and(|n| n.is_lowercase()));
            if boundary {
                out.push(std::mem::take(&mut word));
            }
            word.extend(c.to_lowercase());
        }
        if !word.is_empty() {
            out.push(word);
        }
    }
    out
}

fn contains_run(haystack: &[String], needle: &[String]) -> bool {
    !needle.is_empty() && haystack.windows(needle.len()).any(|w| w == needle)
}

/// Identifiers of a Rust file with their `path::` qualifier, outside
/// `#[cfg(test)]` items. Comments and literals are not tokens.
fn rust_identifiers(text: &str) -> anyhow::Result<Vec<(Option<String>, String)>> {
    let stream = TokenStream::from_str(text).map_err(|e| anyhow::anyhow!("{e}"))?;
    let mut out = Vec::new();
    collect_rust(stream, &mut out);
    Ok(out)
}

fn collect_rust(stream: TokenStream, out: &mut Vec<(Option<String>, String)>) {
    let tokens: Vec<TokenTree> = stream.into_iter().collect();
    let mut i = 0;
    let mut skip_next_item = false;
    while i < tokens.len() {
        match &tokens[i] {
            TokenTree::Punct(p) if p.as_char() == '#' => {
                if let Some(TokenTree::Group(attr)) = tokens.get(i + 1)
                    && attr.delimiter() == Delimiter::Bracket
                {
                    let attr = attr.stream().to_string().replace(' ', "");
                    if attr.starts_with("cfg(test")
                        || attr == "test"
                        || attr.starts_with("tokio::test")
                    {
                        skip_next_item = true;
                    }
                    i += 2;
                    continue;
                }
            }
            TokenTree::Group(group) => {
                if skip_next_item && group.delimiter() == Delimiter::Brace {
                    skip_next_item = false;
                } else {
                    collect_rust(group.stream(), out);
                }
            }
            TokenTree::Ident(ident) => {
                if !skip_next_item {
                    let qualifier = qualifier_before(&tokens, i);
                    out.push((qualifier, ident.to_string()));
                }
            }
            TokenTree::Punct(p) if skip_next_item && p.as_char() == ';' => skip_next_item = false,
            _ => {}
        }
        i += 1;
    }
}

fn qualifier_before(tokens: &[TokenTree], i: usize) -> Option<String> {
    if i < 3 {
        return None;
    }
    match (&tokens[i - 3], &tokens[i - 2], &tokens[i - 1]) {
        (TokenTree::Ident(q), TokenTree::Punct(a), TokenTree::Punct(b))
            if a.as_char() == ':' && b.as_char() == ':' =>
        {
            Some(q.to_string())
        }
        _ => None,
    }
}

/// Identifiers of a TypeScript or protobuf file, skipping comments and string
/// literals (template literal `${…}` bodies are code).
fn c_like_identifiers(text: &str) -> Vec<(Option<String>, String)> {
    let chars: Vec<char> = text.chars().collect();
    let mut out = Vec::new();
    let mut i = 0;
    let mut template_depth: Vec<usize> = Vec::new();
    let mut brace_depth = 0usize;
    let mut last: Vec<String> = Vec::new();
    while i < chars.len() {
        let c = chars[i];
        let next = chars.get(i + 1).copied();
        if c == '/' && next == Some('/') {
            while i < chars.len() && chars[i] != '\n' {
                i += 1;
            }
        } else if c == '/' && next == Some('*') {
            i += 2;
            while i + 1 < chars.len() && !(chars[i] == '*' && chars[i + 1] == '/') {
                i += 1;
            }
            i += 2;
        } else if c == '"' || c == '\'' {
            i = skip_quoted(&chars, i, c);
        } else if c == '`' {
            i = skip_template(&chars, i + 1, &mut template_depth, brace_depth);
        } else if c == '}' && template_depth.last() == Some(&brace_depth) {
            template_depth.pop();
            i = skip_template(&chars, i + 1, &mut template_depth, brace_depth);
        } else if c.is_alphabetic() || c == '_' || c == '$' {
            let start = i;
            while i < chars.len()
                && (chars[i].is_alphanumeric() || chars[i] == '_' || chars[i] == '$')
            {
                i += 1;
            }
            let ident: String = chars[start..i].iter().collect();
            let qualifier = (last.len() >= 2 && last[last.len() - 1] == ".")
                .then(|| last[last.len() - 2].clone());
            last.push(ident.clone());
            out.push((qualifier, ident));
            continue;
        } else {
            if c == '{' {
                brace_depth += 1;
            } else if c == '}' {
                brace_depth = brace_depth.saturating_sub(1);
            }
            if !c.is_whitespace() {
                last.push(c.to_string());
            }
            i += 1;
        }
        if last.len() > 4 {
            last.drain(..last.len() - 4);
        }
    }
    out
}

fn skip_quoted(chars: &[char], start: usize, quote: char) -> usize {
    let mut i = start + 1;
    while i < chars.len() && chars[i] != quote && chars[i] != '\n' {
        if chars[i] == '\\' {
            i += 1;
        }
        i += 1;
    }
    i + 1
}

/// Skip template literal text from `i`; stop after the closing backtick, or
/// after `${` (recording the brace depth that closes the substitution).
fn skip_template(
    chars: &[char],
    mut i: usize,
    template_depth: &mut Vec<usize>,
    brace_depth: usize,
) -> usize {
    while i < chars.len() {
        match chars[i] {
            '\\' => i += 2,
            '`' => return i + 1,
            '$' if chars.get(i + 1) == Some(&'{') => {
                template_depth.push(brace_depth);
                return i + 2;
            }
            _ => i += 1,
        }
    }
    i
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use super::*;

    fn repository() -> (PathBuf, Config) {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let text = std::fs::read_to_string(root.join("crates/xtask/boundary.toml")).unwrap();
        (root, toml::from_str(&text).unwrap())
    }

    #[test]
    fn core_names_no_bundle_domain_word() {
        let (root, config) = repository();
        let found = identifier_findings(&root, &config).unwrap();
        assert!(
            found.is_empty(),
            "core source names bundle domain words (crates/xtask/boundary.toml): {found:?}"
        );
    }

    #[test]
    fn rings_depend_only_inward() {
        let (root, config) = repository();
        let found = crate::rings::violations(&root, &config.rings).unwrap();
        assert!(
            found.is_empty(),
            "crates depend on an outer ring (crates/xtask/boundary.toml): {found:?}"
        );
    }

    #[test]
    fn splits_identifier_words() {
        assert_eq!(words("SubagentGovernor"), ["subagent", "governor"]);
        assert_eq!(words("run_mailbox_service"), ["run", "mailbox", "service"]);
        assert_eq!(words("LSPPlane"), ["lsp", "plane"]);
        assert_eq!(words("HostLoopDriver"), ["host", "loop", "driver"]);
        assert!(contains_run(
            &words("NativeLoopDriver"),
            &words("loop_driver")
        ));
        assert!(!contains_run(&words("steam"), &words("team")));
    }

    #[test]
    fn rust_scan_ignores_comments_literals_tests_and_exemptions() {
        let src = r#"
            // subagent in a comment
            /// Doc about the workflow.
            fn plain(f: &mut fmt::Formatter<'_>) { let s = "mailbox"; let (tx, rx) = mpsc::channel(1); }
            fn real_hit() { let goal_driver = 1; }
            #[cfg(test)]
            mod tests { fn team() {} }
            #[test]
            fn resident_case() {}
        "#;
        let exempt = vec!["fmt::Formatter".to_owned(), "mpsc::channel".to_owned()];
        let words_found: BTreeSet<String> = rust_identifiers(src)
            .unwrap()
            .into_iter()
            .filter(|(q, i)| !exempt_check(&exempt, q, i))
            .flat_map(|(_, i)| words(&i))
            .collect();
        assert!(words_found.contains("goal"));
        for absent in [
            "subagent",
            "workflow",
            "mailbox",
            "team",
            "resident",
            "formatter",
            "channel",
        ] {
            assert!(!words_found.contains(absent), "{absent} leaked");
        }
    }

    fn exempt_check(exempt: &[String], q: &Option<String>, i: &str) -> bool {
        super::exempt(exempt, "crates/demo/src/lib.rs", q.as_deref(), i)
    }

    #[test]
    fn c_like_scan_skips_strings_comments_and_template_text() {
        let src = "// team\nconst a = 'subagent'; const b = `workflow ${goalName} text`; /* lsp */ const mailboxView = 1";
        let idents: Vec<String> = c_like_identifiers(src)
            .into_iter()
            .map(|(_, i)| i)
            .collect();
        assert!(idents.contains(&"goalName".to_owned()));
        assert!(idents.contains(&"mailboxView".to_owned()));
        for absent in ["team", "subagent", "workflow", "lsp", "text"] {
            assert!(!idents.iter().any(|i| i == absent), "{absent} leaked");
        }
    }
}
