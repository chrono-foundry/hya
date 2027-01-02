//! Classification of the last completed step, shared with the headless driver.
use hya_domain::domain::{FinishReason, PartProjection};
use std::borrow::Cow;

const MAX_ANNOUNCEMENT_CHARS: usize = 400;
const QUOTE_CHARS: usize = 200;
const LEADS: &str = "now let me|now i'll|now i will|now verify|now check|now run|now write|now test|\
    next, let me|next let me|next i'll|let me |i'll now|i will now|i'll start by |i will start by |\
    i'll begin by |i will begin by |i'll first |i will first |first, i'll |first i'll |\
    first, i will |first i will |first, let me |first let me |next i will |next, i'll |\
    next, i will |let's start by |let's begin by |先让我|我先来|我先看|我先查|我先检查|我先读|\
    我先运行|现在我来|现在我|现在来|接下来我|接下来|下面我|我来|我现在|然后我";
const NOT_LEADS: &[&str] = &["let me know", "如需", "如果需要"];

#[derive(Debug, PartialEq, Eq)]
pub enum Narration {
    Truncated,
    Announces(String),
    MalformedToolMarkup(String),
    SpuriousSummary,
    Empty,
    NoToolRan,
}

/// Classify only the caller-supplied last step. A completed tool call
/// suppresses narration detection. Length always takes precedence.
pub fn classify_ending(parts: &[PartProjection], finish: FinishReason) -> Option<Narration> {
    if finish == FinishReason::Length {
        return Some(Narration::Truncated);
    }
    let mut text = None;
    for p in parts {
        match p {
            PartProjection::Tool { .. } => return None,
            PartProjection::Text { text: s, .. } => match text {
                None => text = Some(Cow::Borrowed(s.as_str())),
                Some(ref mut joined) => {
                    let joined = joined.to_mut();
                    joined.push('\n');
                    joined.push_str(s);
                }
            },
            _ => {}
        }
    }
    let text = text.unwrap_or_default();
    if text.trim().is_empty() {
        return Some(Narration::Empty);
    }
    if let Some(m) = malformed_tool_markup(&text) {
        return Some(Narration::MalformedToolMarkup(m));
    }
    if text.trim_end().ends_with("</summary>")
        && text.contains("<analysis>")
        && text.contains("<summary>")
    {
        return Some(Narration::SpuriousSummary);
    }
    announces_next_step(&text).then(|| {
        let p = last_paragraph(text.trim_end());
        let mut q: String = p.chars().take(QUOTE_CHARS).collect();
        if p.chars().nth(QUOTE_CHARS).is_some() {
            q.push('…');
        }
        Narration::Announces(q)
    })
}

fn malformed_tool_markup(text: &str) -> Option<String> {
    if !text.contains(['>', '｜']) {
        return None;
    }
    let outside = outside_closed_code(text).to_lowercase();
    if outside.contains("｜dsml｜") {
        return Some("DSML".into());
    }
    let tail = outside.trim_end();
    if let Some(m) = ["</invoke>", "</tool_call>", "</function_calls>"]
        .into_iter()
        .find(|m| tail.ends_with(m))
    {
        return Some(m.into());
    }
    if let Some(pre) = tail.strip_suffix("calls>")
        && pre
            .strip_suffix('<')
            .unwrap_or(pre)
            .chars()
            .next_back()
            .is_none_or(|c| !c.is_alphanumeric())
    {
        return Some("calls>".into());
    }
    (outside.contains("<parameter ") && tail.ends_with("</result>"))
        .then(|| "<parameter …></result>".into())
}

fn outside_closed_code(text: &str) -> String {
    let (mut out, mut open, mut off) = (text.to_string(), None, 0);
    for line in text.split_inclusive('\n') {
        let tr = line.trim_start();
        let d = tr.chars().next().unwrap_or(' ');
        if matches!(d, '`' | '~') {
            let w = tr.chars().take_while(|c| *c == d).count();
            if w >= 3 {
                match open {
                    None if d != '`' || !tr[w..].contains('`') => open = Some((off, d, w)),
                    Some((s, f, ow)) if d == f && w >= ow && tr[w..].trim().is_empty() => {
                        let e = off + line.len();
                        out.replace_range(s..e, &" ".repeat(e - s));
                        open = None;
                    }
                    _ => {}
                }
            }
        }
        off += line.len();
    }
    let run_len = |bs: &[u8], i: usize| bs[i..].iter().take_while(|c| **c == b'`').count();
    let (limit, mut at) = (open.map_or(text.len(), |(s, _, _)| s), 0);
    while at < limit {
        if out.as_bytes()[at] != b'`' {
            at += 1;
            continue;
        }
        let w = run_len(&out.as_bytes()[..limit], at);
        let (mut end, mut close) = (at + w, None);
        while end < limit {
            if out.as_bytes()[end] == b'`' {
                let cw = run_len(&out.as_bytes()[..limit], end);
                if cw == w {
                    close = Some(end + w);
                    break;
                }
                end += cw;
            } else {
                end += 1;
            }
        }
        if let Some(e) = close {
            out.replace_range(at..e, &" ".repeat(e - at));
            at = e;
        } else {
            at += w;
        }
    }
    out
}

fn announces_next_step(text: &str) -> bool {
    let p = last_paragraph(text.trim_end());
    if p.ends_with(':') || p.ends_with('：') {
        return true;
    }
    let Some(sent) = p
        .chars()
        .nth(MAX_ANNOUNCEMENT_CHARS)
        .is_none()
        .then(|| last_sentence(p))
        .flatten()
    else {
        return false;
    };
    sent.split("**")
        .flat_map(|part| {
            std::iter::once(part).chain(
                part.match_indices(['，', ',', '；', ';', '…', '—'])
                    .map(|(i, d)| &part[i + d.len()..]),
            )
        })
        .any(|c| {
            let c = c.trim_start().to_lowercase().replace('\u{2019}', "'");
            LEADS.split('|').any(|l| c.starts_with(l))
                && !NOT_LEADS.iter().any(|n| c.starts_with(n))
        })
}

fn last_paragraph(text: &str) -> &str {
    text.rsplit("\n\n")
        .map(str::trim)
        .find(|p| {
            !p.is_empty()
                && !p
                    .chars()
                    .all(|c| c.is_whitespace() || matches!(c, '-' | '_' | '*' | '─' | '━'))
        })
        .unwrap_or("")
}

fn last_sentence(p: &str) -> Option<&str> {
    let (mut out, mut start, mut chars) = (Vec::new(), 0, p.char_indices().peekable());
    while let Some((i, c)) = chars.next() {
        let is_end = matches!(c, '。' | '！' | '？')
            || (matches!(c, '.' | '!' | '?')
                && chars.peek().is_none_or(|(_, n)| n.is_whitespace()));
        if is_end {
            let next = i + c.len_utf8();
            out.push(&p[start..next]);
            start = next;
        }
    }
    out.push(&p[start..]);
    out.into_iter().rev().map(str::trim).find(|s| {
        !s.trim_end_matches(['.', '!', '?', '。', '！', '？'])
            .is_empty()
    })
}

/// Only ordinary progress language from one visible text part can be
/// disclosed. Reject the whole step before taking a suffix. A denylist of
/// secret formats would still admit arbitrary identifiers and tool output.
pub(crate) fn answer_tail(parts: &[PartProjection]) -> Option<&str> {
    let mut visible = None;
    for part in parts {
        match part {
            PartProjection::Text { text, .. } if visible.is_none() => visible = Some(text.trim()),
            PartProjection::Reasoning { .. } => {}
            _ => return None,
        }
    }
    let text = visible.filter(|s| !s.is_empty())?;
    const EN: &str = "I I'll We The It Next Now Let This Done All Tests Checking \
        we a an the it and then that this now next let me will can to of for is are was have \
        has been first last again still in on with by from here all start begin continue run \
        check review verify finish complete running checking working finished completed done \
        passed failed task work step steps test tests checks changes results build remaining \
        final answer progress ready more need time part fix";
    const ZH: &str = "接下来 现在 然后 让我 我们 我 会 再 先 来 继续 检查 运行 测试 验证 构建 \
        完成 工作 任务 步骤 下一步 正在 已经 已 全部 通过 失败 结果 修改 的 了";
    for word in text.split([' ', ',', '.', '!', '?', '。', '，', '！', '？', '、']) {
        if word.is_empty() {
            continue;
        }
        if word.is_ascii() {
            if !EN.split_ascii_whitespace().any(|w| w == word) {
                return None;
            }
        } else {
            let mut rest = word;
            while !rest.is_empty() {
                rest = ZH
                    .split_ascii_whitespace()
                    .find_map(|w| rest.strip_prefix(w))?;
            }
        }
    }
    // A dotted pair can be a filename even if both words are allowed.
    if text
        .split('.')
        .skip(1)
        .any(|s| !s.is_empty() && !s.starts_with(' '))
    {
        return None;
    }
    Some(
        &text[text
            .char_indices()
            .nth_back(QUOTE_CHARS - 1)
            .map_or(0, |(i, _)| i)..],
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn announces_and_malformed_markup_detection() {
        assert!(announces_next_step(
            "All edits are in, **now let me** run the checks."
        ));
        assert!(announces_next_step("下一步："));
        assert!(!announces_next_step(
            "Done. Let me know if you need anything else."
        ));
        assert_eq!(
            malformed_tool_markup("<invoke name=\"x\"></invoke>").as_deref(),
            Some("</invoke>")
        );
        assert_eq!(
            malformed_tool_markup("```xml\n</invoke>\n```\nAll good."),
            None
        );
    }

    #[test]
    fn answer_tail_checks_the_whole_step_before_limiting_unicode() {
        let text = |s: &str| PartProjection::Text {
            id: hya_domain::domain::PartId::new(),
            text: s.into(),
        };
        let long = "我会继续检查。".repeat(40);
        let parts = [text(&long)];
        let tail = answer_tail(&parts).unwrap_or_default();
        assert_eq!(tail.chars().count(), 200);
        assert!(long.ends_with(tail));
        for secret in [
            "<invoke>",
            "work.test",
            "/work",
            "Bearer xyz",
            "opaqueID",
            "ssh:",
            "{\"a\":2}",
            "test_key",
            "token",
            "password",
            "口令",
            "<summary>",
        ] {
            assert_eq!(answer_tail(&[text(&format!("{secret} {long}"))]), None);
        }
        assert_eq!(
            answer_tail(&[text("Now let me check."), text("Done.")]),
            None
        );
        assert_eq!(
            answer_tail(&[text("Now let me check.")]),
            Some("Now let me check.")
        );
    }

    #[test]
    fn classify_only_visible_parts_and_prioritize_length() {
        use hya_domain::domain::PartId;
        let text = |s: &str| PartProjection::Text {
            id: PartId::new(),
            text: s.into(),
        };
        let hidden = PartProjection::Reasoning {
            id: PartId::new(),
            text: "</invoke>".into(),
            reason: None,
            provider_data: None,
        };
        let parts = [hidden, text("  "), text("Done.")];
        assert_eq!(
            classify_ending(&parts[..2], FinishReason::Stop),
            Some(Narration::Empty)
        );
        assert_eq!(classify_ending(&parts, FinishReason::Stop), None);
        let summary = [
            text("<analysis>…</analysis>"),
            text("<summary>ab</summary>"),
        ];
        assert_eq!(
            classify_ending(&summary, FinishReason::Stop),
            Some(Narration::SpuriousSummary)
        );
        assert_eq!(
            classify_ending(&summary, FinishReason::Length),
            Some(Narration::Truncated)
        );
        assert_eq!(
            classify_ending(
                &[text("Done."), text("Now let me check.")],
                FinishReason::Stop
            ),
            Some(Narration::Announces("Done.\nNow let me check.".to_owned()))
        );
    }
}
