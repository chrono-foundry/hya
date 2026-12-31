//! Global tool-output size guard for default and coding tool envelopes.

use crate::tool::preview::{
    PREVIEW_HEAD_BYTES, PREVIEW_MIN_OMITTED_BYTES, PREVIEW_TAIL_BYTES, Preview,
};
use crate::tool::uri::{ArtifactId, ArtifactStore};
use crate::tool::{MAX_CODING_ATTACHMENT_BYTES as ATT, ToolResultPolicy};
use serde_json::{Map, Value, json};

tokio::task_local! { pub static RECENT_ARTIFACTS: Vec<ArtifactId>; }
// Scoped to a model's direct Bash dispatch. Programmatic tool callers
// (including Code Mode) and user-issued commands retain their contract.
tokio::task_local! { pub static BASH_PREVIEW: Preview; }

/// Replace the middle of a long text with a marker that names its artifact.
/// Both cuts prefer a line break in the inner half of their part. Returns
/// `None` when the text is short or the marker would save next to nothing.
pub fn head_tail_preview(text: &str, artifact: &str) -> Option<String> {
    let tail_from = text.len().checked_sub(PREVIEW_TAIL_BYTES)?;
    if tail_from <= PREVIEW_HEAD_BYTES {
        return None;
    }
    let half = text.floor_char_boundary(PREVIEW_HEAD_BYTES / 2);
    let mut head_end = text.floor_char_boundary(PREVIEW_HEAD_BYTES);
    if let Some(nl) = text[half..head_end].rfind('\n') {
        head_end = half + nl + 1;
    }
    let mut tail_start = text.ceil_char_boundary(tail_from);
    let half = text.floor_char_boundary(tail_from + PREVIEW_TAIL_BYTES / 2);
    if let Some(nl) = text[tail_start..half].find('\n') {
        tail_start += nl + 1;
    }
    let (head, omitted, tail) = (
        &text[..head_end],
        &text[head_end..tail_start],
        &text[tail_start..],
    );
    if omitted.len() < PREVIEW_MIN_OMITTED_BYTES {
        return None;
    }
    let sep = if head.ends_with('\n') { "" } else { "\n" };
    let lines = match omitted.matches('\n').count() {
        0 => String::new(),
        n => format!(" ({n} lines)"),
    };
    Some(format!(
        "{head}{sep}[… {} bytes{lines} omitted from {} bytes total. Full output: {artifact} — use `read` with `{artifact}` (offset/limit) or `{artifact}?search=words`.]\n{tail}",
        omitted.len(),
        text.len(),
    ))
}

pub const MAX_TOOL_OUTPUT_CHARS: usize = 5000;
pub const MAX_CODING_OUTPUT_BYTES: usize = 50 * 1024;
pub const MAX_METADATA_ITEMS: usize = 128;
const OUT: usize = MAX_CODING_OUTPUT_BYTES;
const M_LG: &str = "display groups rows preview output text entries loaded noopLocations matches files jobs running";
const M_SM: &str = "artifact originalBytes returnedBytes compressionStrategy truncated nextOffset classification recovered bytes hardLink handle postWriteNormalized count total exit filepath existed created executable timedOut durationMs timeoutSeconds timeoutClamped deadlineCapped pgid stillRunning background jobId logPath tty service notify status pty cwd lineStart lineEnd totalLines offset totalEntries additions deletions type path isMatch outputTruncated titleTruncated displayTruncated diffTruncated attachmentsTruncated diagnosticsTruncated warningsTruncated rowsTruncated groupsTruncated metadataTruncated unknownFieldsDropped envelopeTruncated";
const T_DP: &str = "content stdout stderr paths matches files command";
const T_SM: &str =
    "exit_code exit ok bytes created replaced total status still_running timed_out timeout job_id";

pub const fn json_char_len(c: char) -> usize {
    match c {
        '"' | '\\' | '\u{08}' | '\u{0c}' | '\n' | '\r' | '\t' => 2,
        ..' ' => 6,
        _ => c.len_utf8(),
    }
}
pub fn serialized_string_len(s: &str) -> usize {
    // JSON leaves UTF-8 bytes unchanged except for ASCII escapes.
    const EXTRA: [u8; 256] = {
        let mut extra = [0; 256];
        let mut byte = 0;
        while byte < 128 {
            extra[byte] = (json_char_len(byte as u8 as char) - 1) as u8;
            byte += 1;
        }
        extra
    };
    2 + s.len()
        + s.bytes()
            .map(|b| usize::from(EXTRA[b as usize]))
            .sum::<usize>()
}
pub fn serialized_string_len_within(s: &str, max: usize) -> bool {
    s.len().saturating_add(2) <= max && serialized_string_len(s) <= max
}
/// Length of the JSON encoding of `v`.
pub fn slen<T: serde::Serialize>(v: &T) -> usize {
    struct Size(usize);
    impl std::io::Write for Size {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0 += bytes.len();
            Ok(bytes.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let mut size = Size(0);
    serde_json::to_writer(&mut size, v).map_or(usize::MAX, |()| size.0)
}
fn has(l: &str, k: &str) -> bool {
    l.split(' ').any(|x| x == k)
}
#[must_use]
pub fn cap_tool_output_with_policy(output: Value, policy: ToolResultPolicy) -> Value {
    match policy {
        ToolResultPolicy::Default => cap_text(output, None),
        ToolResultPolicy::SelfBudgeted => output,
        ToolResultPolicy::Coding => cap_coding(output, false),
        ToolResultPolicy::CodingWithDiff => cap_coding(output, true),
    }
}
/// Shorten a long text. With a store, the whole text is kept as an artifact.
pub fn cap_text(o: Value, sp: Option<(&ArtifactStore, &str)>) -> Value {
    let encoded;
    let t = if let Some(text) = o.as_str() {
        text
    } else {
        encoded = o.to_string();
        &encoded
    };
    let n = t.chars().count();
    if n <= MAX_TOOL_OUTPUT_CHARS {
        return o;
    }
    let h: String = t.chars().take(2000).collect();
    let tl = &t[t.char_indices().rev().nth(2499).map_or(0, |(i, _)| i)..];
    let (om, id) = (
        n - 4500,
        sp.and_then(|(s, k)| s.store(k, "text/plain", t.as_bytes()).ok()),
    );
    let (full, mark) = match id {
        Some(m) => (
            format!(
                " Full output: artifact://{} — read that handle for the rest",
                m.id
            ),
            format!("[… {om} chars omitted; full output: artifact://{} …]", m.id),
        ),
        None => (String::new(), format!("[… {om} chars omitted …]")),
    };
    Value::String(format!(
        "[tool output truncated: original {n} chars; showing first 2000 and last 2500 chars.{full}]\n{h}\n{mark}\n{tl}"
    ))
}
fn bstr(mut s: String, max: usize, ln: bool, hit: &mut bool) -> String {
    if serialized_string_len_within(&s, max) {
        return s;
    }
    *hit = true;
    let (nl, mut u, mut fit) = (ln && s.contains('\n'), 2, 0);
    for (i, c) in s.char_indices() {
        let (n, w) = (i + c.len_utf8(), json_char_len(c));
        if n > max || u + w > max {
            break;
        }
        (u, fit) = (u + w, n);
    }
    s.truncate(fit);
    ln.then(|| s.truncate(s.rfind('\n').unwrap_or(if nl { 0 } else { s.len() })));
    s
}
fn bound(v: Value, max: usize, d: usize, lim: usize, ln: bool, hit: &mut bool) -> Value {
    match v {
        Value::String(s) => Value::String(bstr(s, max, ln, hit)),
        Value::Array(mut a) => {
            *hit |= (d == 0 && !a.is_empty()) || a.len() > lim;
            a.truncate(if d == 0 { 0 } else { lim });
            let sub = max.saturating_sub(2);
            // Removing elements from the end until the JSON fits is exactly
            // keeping the longest fitting prefix. Never encode a discarded tail.
            let mut used = 2;
            for (i, x) in a.iter_mut().enumerate() {
                *x = bound(std::mem::take(x), sub, d - 1, lim, false, hit);
                used += usize::from(i != 0) + slen(x);
                if used > max {
                    a.truncate(i);
                    *hit = true;
                    break;
                }
            }
            Value::Array(a)
        }
        Value::Object(m) => {
            *hit |= (d == 0 && !m.is_empty()) || m.len() > lim;
            let take = if d == 0 { 0 } else { lim };
            let mut o: Map<String, Value> = m
                .into_iter()
                .take(take)
                .map(|(k, v)| {
                    let k = bstr(k, 128, false, hit);
                    let sub = max.saturating_sub(serialized_string_len(&k) + 3);
                    (k, bound(v, sub, d - 1, lim, false, hit))
                })
                .collect();
            // Truncated keys can collide. Measure only once the map has
            // resolved duplicates and established its serialization order.
            let mut used = 2;
            o.retain(|k, v| {
                if used <= max {
                    used += usize::from(used != 2) + serialized_string_len(k) + 1 + slen(v);
                }
                *hit |= used > max;
                used <= max
            });
            Value::Object(o)
        }
        s if slen(&s) > max => {
            *hit = true;
            Value::Null
        }
        s => s,
    }
}
fn cf(v: &mut Value, c: (usize, usize, bool, &'static str), fl: &mut Vec<&'static str>) -> bool {
    let mut h = false;
    *v = bound(std::mem::take(v), c.0, 8, c.1, c.2, &mut h);
    h.then(|| fl.push(c.3));
    true
}
fn cap_diag(v: &mut Value, fl: &mut Vec<&'static str>) -> bool {
    if let Value::Object(ps) = v {
        let orig = ps.len();
        ps.retain(|p, rs| {
            serialized_string_len_within(p, 4096)
                && rs.as_array_mut().is_some_and(|a| {
                    let n = a.len();
                    a.retain(|r| slen(r) <= 2048);
                    (a.len() < n).then(|| fl.push("diagnosticsTruncated"));
                    !a.is_empty()
                })
        });
        (ps.len() < orig).then(|| fl.push("diagnosticsTruncated"));
    }
    cf(v, (32768, 16, false, "diagnosticsTruncated"), fl)
}
fn cap_att(v: &mut Value, fl: &mut Vec<&'static str>) -> bool {
    let Value::Array(vs) = v else {
        fl.push("attachmentsTruncated");
        *v = json!([]);
        return true;
    };
    let (mut u, orig) = (2usize, vs.len());
    vs.retain_mut(|it| {
        it.as_object_mut().is_some_and(|o| {
            // The exact escaped size is checked once below, as part of the
            // complete attachment. Reject oversized raw URLs before scanning.
            let uok = o
                .get("url")
                .and_then(Value::as_str)
                .is_some_and(|s| s.len() <= ATT - 2);
            o.retain(|k, av| match k.as_str() {
                "type" | "mime" if av.is_string() => {
                    cf(av, (2048, 1, false, "metadataTruncated"), fl)
                }
                "url" => uok,
                _ => {
                    fl.extend([
                        "unknownFieldsDropped",
                        "metadataTruncated",
                        "attachmentsTruncated",
                    ]);
                    false
                }
            });
            let sz = 1 + slen(o);
            let fit = uok && u + sz <= ATT;
            fit.then(|| u += sz).is_some()
        })
    });
    vs.truncate(16);
    (vs.len() < orig).then(|| fl.push("attachmentsTruncated"));
    true
}
fn cap_coding(output: Value, diff: bool) -> Value {
    let Value::Object(mut fs) = output else {
        return match output {
            Value::String(s) => cap_text(Value::String(s), None),
            o => {
                let b = bound(o, OUT, 8, 128, false, &mut false);
                if slen(&b) <= OUT { b } else { Value::Null }
            }
        };
    };
    let mut fl: Vec<&'static str> = vec![];
    let mut meta = match fs.remove("metadata") {
        None => Map::new(),
        Some(Value::Object(m)) => m,
        Some(_) => {
            fl.push("metadataTruncated");
            Map::new()
        }
    };
    meta.retain(|k, v| match k.as_str() {
        "outputPath" | "exitPath" => {
            let ok = v
                .as_str()
                .is_some_and(|p| serialized_string_len_within(p, 32 * 1024));
            (!ok).then(|| fl.push("metadataTruncated"));
            ok
        }
        "diagnostics" => cap_diag(v, &mut fl),
        "filediff" => {
            if !diff
                && v.as_object_mut()
                    .is_some_and(|o| o.remove("patch").is_some())
            {
                fl.push("diffTruncated");
            }
            cf(v, (OUT, 128, false, "diffTruncated"), &mut fl)
        }
        "diff" | "patch" if diff => cf(v, (OUT, 128, false, "diffTruncated"), &mut fl),
        "warnings" => cf(v, (32768, 16, false, "warningsTruncated"), &mut fl),
        s if has(M_LG, s) => {
            let lim = match s {
                "groups" => 100,
                "rows" | "display" => 2000,
                _ => MAX_METADATA_ITEMS,
            };
            cf(v, (OUT, lim, false, "displayTruncated"), &mut fl)
        }
        s if has(M_SM, s) => cf(v, (2048, 128, false, "metadataTruncated"), &mut fl),
        _ => {
            fl.extend(["unknownFieldsDropped", "metadataTruncated"]);
            false
        }
    });
    fs.entry("title").or_insert_with(|| json!(""));
    fs.entry("output").or_insert_with(|| json!(""));
    fs.retain(|k, v| match k.as_str() {
        "title" => cf(v, (512, 128, false, "titleTruncated"), &mut fl),
        "output" => cf(v, (OUT, 128, true, "outputTruncated"), &mut fl),
        "attachments" => cap_att(v, &mut fl),
        s if has(T_DP, s) => cf(v, (OUT, 128, true, "displayTruncated"), &mut fl),
        s if has(T_SM, s) => cf(v, (2048, 128, false, "metadataTruncated"), &mut fl),
        _ => {
            fl.extend(["unknownFieldsDropped", "metadataTruncated"]);
            false
        }
    });
    fs.insert("metadata".into(), Value::Object(meta));
    let flush = |e: &mut Map<String, Value>, fl: &[&str]| {
        if !fl.is_empty()
            && let Some(Value::Object(m)) = e.get_mut("metadata")
        {
            m.insert("truncated".into(), json!(true));
            for &k in fl {
                m.insert(k.into(), json!(true));
            }
        }
    };
    let fits = |e: &Map<String, Value>| {
        // Attachments have their own budget. Title, output and metadata
        // always remain, so count one comma per field after the first.
        let mut used = 2;
        for (k, v) in e {
            if k != "attachments" {
                used += usize::from(used != 2) + serialized_string_len(k) + 1 + slen(v);
                if used > 256 * 1024 {
                    return false;
                }
            }
        }
        true
    };
    flush(&mut fs, &fl);
    while !fits(&fs) {
        if ["matches", "paths", "files", "stdout", "stderr", "content"]
            .into_iter()
            .any(|k| fs.remove(k).is_some())
        {
            fl.push("displayTruncated");
            flush(&mut fs, &fl);
            continue;
        }
        if let Some(Value::Object(m)) = fs.get_mut("metadata") {
            for k in ["diagnostics", "warnings", "display", "filediff"] {
                m.remove(k);
            }
        }
        fs.retain(|k, _| matches!(k.as_str(), "title" | "output" | "metadata" | "attachments"));
        fl.push("envelopeTruncated");
        flush(&mut fs, &fl);
        break;
    }
    Value::Object(fs)
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    #[test]
    fn head_tail_preview_cuts_on_char_boundaries_and_saves_bytes() {
        let uri = "artifact://tool_1798106587289_94064_0.txt";
        for (unit, line) in ["中", "🦀", "é", "x"]
            .into_iter()
            .flat_map(|c| [(c, ""), (c, "\n")])
        {
            let body = format!("{}{line}", unit.repeat(20)).repeat(700);
            // Every alignment of the cuts against a line of up to 81 bytes.
            for pad in 0..=81 {
                let text = "a".repeat(pad) + &body;
                let got = head_tail_preview(&text, uri).unwrap();
                let (head, rest) = got.split_once("[… ").unwrap();
                let (marker, tail) = rest.split_once(".]\n").unwrap();
                let omitted: usize = marker.split(' ').next().unwrap().parse().unwrap();
                let head = if line.is_empty() {
                    head.strip_suffix('\n').unwrap()
                } else {
                    head
                };
                assert!(text.starts_with(head) && text.ends_with(tail));
                assert_eq!(head.len() + omitted + tail.len(), text.len());
                assert!(marker.contains(&format!("from {} bytes total", text.len())));
                assert!(head.len() <= PREVIEW_HEAD_BYTES && tail.len() <= PREVIEW_TAIL_BYTES);
                assert!(
                    head.len() >= PREVIEW_HEAD_BYTES / 2 - 3
                        && tail.len() >= PREVIEW_TAIL_BYTES / 2
                );
            }
        }
        for n in (8000..9000).step_by(20) {
            let text = "x".repeat(n);
            assert_eq!(head_tail_preview(&text, uri).is_some(), n >= 8192 + 512);
            assert!(head_tail_preview(&text, uri).is_none_or(|p| p.len() < n));
        }
    }

    #[test]
    fn bounds_keep_the_longest_serialized_prefix() {
        // A first value that itself needs truncation is bounded before
        // deciding whether the enclosing array can keep it.
        let mut hit = false;
        assert_eq!(bound(json!(["a"]), 4, 8, 128, false, &mut hit), json!([""]));
        assert!(hit);
        for mut expected in [
            json!(["", "\n", "尾", true, null, -123, "last"]),
            json!({"a": "", "quoted\"": 42, "尾": true, "b": null}),
        ] {
            let original = expected.clone();
            for max in (2..=80).rev() {
                while serde_json::to_vec(&expected).unwrap().len() > max {
                    match &mut expected {
                        Value::Array(a) => {
                            a.pop();
                        }
                        Value::Object(o) => {
                            let last = o.keys().next_back().unwrap().clone();
                            o.shift_remove(&last);
                        }
                        _ => unreachable!(),
                    }
                }
                let mut hit = false;
                let actual = bound(original.clone(), max, 8, 128, false, &mut hit);
                assert_eq!(actual, expected, "budget {max}");
                assert_eq!(hit, original != expected);
            }
        }
    }

    #[test]
    fn default_cap_and_spill_preserve_small_and_truncate_large_utf8() {
        let ascii: String = (0..=127).map(char::from).collect();
        for text in ["", &ascii, "quotes: \" \\", "漢字🦀"] {
            let w = serde_json::to_string(text).unwrap().len();
            assert_eq!(serialized_string_len(text), w);
            assert!(
                serialized_string_len_within(text, w) && !serialized_string_len_within(text, w - 1)
            );
        }
        let small = json!({"results": ["a", "b"]});
        assert_eq!(
            cap_tool_output_with_policy(small.clone(), ToolResultPolicy::Default),
            small
        );
        let body = format!("HEADER {} FOOTER", "你".repeat(MAX_TOOL_OUTPUT_CHARS));
        let capped = cap_tool_output_with_policy(Value::String(body), ToolResultPolicy::Default);
        assert!(
            capped
                .as_str()
                .unwrap()
                .starts_with("[tool output truncated:")
        );
    }

    #[test]
    fn small_write_and_edit_results_carry_no_truncation_flags() {
        let filediff = json!({"file": "/w/a.txt", "patch": "+1\n", "additions": 1, "deletions": 0});
        for (policy, output) in [
            (
                ToolResultPolicy::Coding,
                json!({"title": "a.txt", "output": "Wrote 1 bytes to a.txt.", "ok": true, "bytes": 1, "created": true,
                    "metadata": {"path": "/w/a.txt", "bytes": 1, "existed": false, "created": true, "postWriteNormalized": true, "diagnostics": {}}}),
            ),
            (
                ToolResultPolicy::Coding,
                json!({"title": "local://a.txt", "output": "Wrote 1 bytes to local://a.txt.", "ok": true, "bytes": 1,
                    "metadata": {"path": "/w/a.txt", "bytes": 1, "existed": true, "created": false, "handle": "local://a.txt"}}),
            ),
            (
                ToolResultPolicy::CodingWithDiff,
                json!({"title": "a.txt", "output": "Replaced 1 occurrence in a.txt.", "replaced": 1, "created": false,
                    "metadata": {"path": "/w/a.txt", "bytes": 1, "diff": "+1\n", "filediff": filediff, "postWriteNormalized": true}}),
            ),
        ] {
            assert_eq!(cap_tool_output_with_policy(output.clone(), policy), output);
        }
    }

    #[test]
    fn coding_envelope_bounds_diff_attachments_diagnostics_and_malformed_inputs() {
        let env = json!({
            "title": "src/main.rs", "output": "x".repeat(MAX_CODING_OUTPUT_BYTES + 100),
            "metadata": {
                "evil": "z".repeat(256 * 1024), "outputPath": "p".repeat(32 * 1024),
                "diff": "-a\n+b\n".repeat(MAX_CODING_OUTPUT_BYTES),
                "warnings": (0..30).map(|_| "w".repeat(2048 + 10)).collect::<Vec<_>>(),
                "diagnostics": {"p".repeat(4100): [{"message": "drop"}], "/a.rs": [{"message": "ok"}]},
                "display": {"type": "file", "text": "final"},
            },
            "attachments": [{"type": "file", "mime": "image/png", "url": format!("data:image/png;base64,{}", "A".repeat(ATT))}],
        });
        let c = cap_tool_output_with_policy(env, ToolResultPolicy::CodingWithDiff);
        let m = c["metadata"].as_object().unwrap();
        assert!(
            !m.contains_key("evil")
                && !m.contains_key("outputPath")
                && m["diffTruncated"] == true
                && m["attachmentsTruncated"] == true
                && m["diagnostics"].as_object().unwrap().contains_key("/a.rs")
                && slen(&c) <= 256 * 1024
        );
        let mut nested = json!("leaf");
        for _ in 0..32 {
            nested = json!([nested]);
        }
        assert!(
            slen(&cap_tool_output_with_policy(
                nested,
                ToolResultPolicy::Coding
            )) <= MAX_CODING_OUTPUT_BYTES
        );
    }
}
