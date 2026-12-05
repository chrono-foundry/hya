use std::io::{BufWriter, Write};
use std::path::Path;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use crate::tool::ToolError;
use serde::Serialize;
use serde_json::{Value, json};

use crate::tool::declaration::identifier as tool_identifier;

use crate::code_mode::input::Options;

const MAX_RESULT_CHARS: usize = 4799;

pub(crate) fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |duration| duration.as_millis() as u64)
}

pub(crate) fn status(failure: Option<&str>) -> &'static str {
    if failure.is_some() {
        "failed"
    } else {
        "completed"
    }
}

fn len(text: &str) -> usize {
    text.encode_utf16().count()
}

pub(crate) fn head(text: &str, max: usize) -> &str {
    let mut remaining = max;
    for (index, ch) in text.char_indices() {
        let Some(next) = remaining.checked_sub(ch.len_utf16()) else {
            return &text[..index];
        };
        remaining = next;
    }
    text
}

pub(crate) fn truncate(text: &str, max: usize) -> String {
    if len(text) <= max {
        return text.to_owned();
    }
    let marker = "\n… [truncated] …\n";
    let marker_len = len(marker);
    if max <= marker_len {
        return head(marker, max).into();
    }
    let available = max - marker_len;
    let tail_budget = available / 2;
    let mut start = text.len();
    let mut remaining = tail_budget;
    for (index, ch) in text.char_indices().rev() {
        let Some(next) = remaining.checked_sub(ch.len_utf16()) else {
            break;
        };
        start = index;
        remaining = next;
    }
    format!(
        "{}{marker}{}",
        head(text, available - tail_budget),
        &text[start..]
    )
}

pub(crate) fn component(value: &str) -> String {
    let mut escaped = String::new();
    for b in value.bytes() {
        if b.is_ascii_alphanumeric() || b"-_!~*'()".contains(&b) {
            escaped.push(char::from(b));
        } else {
            use std::fmt::Write as _;
            let _ = write!(escaped, "%{b:02X}");
        }
    }
    escaped
}

#[derive(Clone, Copy, Serialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum Kind {
    Tool,
    Agent,
    Classify,
}

#[derive(Default, Serialize)]
pub(crate) struct AgentTrace {
    #[serde(skip_serializing_if = "Option::is_none")]
    handle: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    session: Option<String>,
    result: Value,
    pub(crate) state_before: Option<String>,
    pub(crate) state_after: Option<String>,
}

#[derive(Serialize)]
pub(crate) struct Entry {
    seq: usize,
    line: usize,
    kind: Kind,
    name: String,
    input: String,
    ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    output: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
    started_ms: u64,
    ms: u64,
    #[serde(flatten)]
    pub(crate) agent: Option<AgentTrace>,
    #[serde(skip_serializing_if = "Option::is_none")]
    abandoned: Option<bool>,
    #[serde(skip)]
    started: Instant,
    #[serde(skip)]
    rendered: String,
}

impl Entry {
    pub(crate) fn new(seq: usize, line: usize, kind: Kind, name: String, input: &str) -> Self {
        Self {
            seq,
            line,
            kind,
            name,
            input: truncate(input, 4000),
            ok: false,
            output: None,
            error: None,
            started_ms: now_ms(),
            ms: 0,
            agent: matches!(kind, Kind::Agent).then(AgentTrace::default),
            abandoned: None,
            started: Instant::now(),
            rendered: String::new(),
        }
    }

    pub(crate) fn complete(&mut self, input: &Value, result: &Result<Value, String>) {
        let elapsed = self.started.elapsed();
        self.ms = elapsed.as_millis() as u64;
        let mut call = self.call_name();
        let summary = match result {
            Ok(output) => {
                let raw = output.to_string();
                self.ok = true;
                self.output = Some(truncate(&raw, 4000));
                match self.kind {
                    Kind::Tool => format!("ok, {} chars", len(&raw)),
                    Kind::Agent => {
                        if let Some(agent) = &mut self.agent {
                            agent.handle = output["handle"].as_str().map(str::to_owned);
                            agent.session = output["session"].as_str().map(str::to_owned);
                            agent.result = output["result"].clone();
                        }
                        format!(
                            "{}, {}",
                            display(&output["status"]),
                            display(&output["handle"])
                        )
                    }
                    Kind::Classify => classify_summary(&mut call, output),
                }
            }
            Err(error) => {
                self.error = Some(error.clone());
                format!("error: {error}")
            }
        };
        match self.kind {
            Kind::Tool => {
                call.push(' ');
                call.push_str(&truncate(&input.to_string(), 180));
            }
            Kind::Agent if input.is_object() => {
                let label = input
                    .get("description")
                    .filter(|v| !v.is_null())
                    .or(input.get("prompt"));
                let label = label.map_or("undefined".into(), Value::to_string);
                let agent = input.get("agent").map_or("undefined".into(), display);
                call.push_str(&format!(" {agent} {label}"));
            }
            Kind::Agent => call.push_str(&format!(" {input}")),
            Kind::Classify => {}
        }
        self.render(&call, &summary, elapsed.as_secs_f64());
    }

    fn call_name(&self) -> String {
        match self.kind {
            Kind::Tool => format!("tools.{}", tool_identifier(&self.name)),
            _ => self.name.clone(),
        }
    }

    fn render(&mut self, call: &str, summary: &str, seconds: f64) {
        self.rendered = format!(
            "#{} L{} {call} -> {summary}, {seconds:.1} s",
            self.seq, self.line
        )
        .replace('\n', " ");
    }

    fn abandon(&mut self) {
        self.abandoned = Some(true);
        self.error = Some("Abandoned when the script ended".into());
        let elapsed = self.started.elapsed();
        self.ms = elapsed.as_millis() as u64;
        self.render(&self.call_name(), "abandoned", elapsed.as_secs_f64());
    }
}

fn display(value: &Value) -> String {
    value
        .as_str()
        .map_or_else(|| value.to_string(), str::to_owned)
}

fn classify_summary(call: &mut String, output: &Value) -> String {
    let Some(answers) = output["answers"].as_object() else {
        return String::new();
    };
    let single = answers.len() == 1;
    answers
        .iter()
        .map(|(id, answer)| {
            let label = if single {
                call.push_str(&format!(" {id}"));
                String::new()
            } else {
                format!("{id} -> ")
            };
            match answer["type"].as_str() {
                Some("choice") => format!(
                    "{label}{} (p={})",
                    display(&answer["choice"]),
                    answer["confidence"]
                ),
                Some("bool") => format!("{label}{}", answer["probability"]),
                _ => format!("{label}{} (p={})", answer["score"], answer["confidence"]),
            }
        })
        .collect::<Vec<_>>()
        .join(", ")
}

#[derive(Default)]
pub(crate) struct RunLog {
    pub(crate) overloaded: bool,
    pub(crate) items: Vec<String>,
    pub(crate) logs: Vec<String>,
    pub(crate) entries: Vec<Entry>,
}

pub(crate) struct Report<'a> {
    pub(crate) script: &'a str,
    pub(crate) args: &'a Value,
    pub(crate) stored: Option<&'a str>,
    pub(crate) save_as: Option<&'a str>,
    pub(crate) options: Options,
    pub(crate) failure: Option<&'a str>,
    pub(crate) started: Instant,
}

impl Report<'_> {
    pub(crate) fn write(self, path: &Path, mut log: RunLog) -> Result<String, ToolError> {
        for entry in &mut log.entries {
            if entry.output.is_none() && entry.error.is_none() {
                entry.abandon();
            }
        }
        let status = status(self.failure);
        let name = self
            .stored
            .map_or_else(String::new, |name| format!(" {name}"));
        let saved = self
            .save_as
            .map_or_else(String::new, |name| format!("\nsaved as {name}"));
        let header = format!(
            "Script{name} {status} in {:.1} s{saved}",
            self.started.elapsed().as_secs_f64()
        );
        if !log.logs.is_empty() {
            log.items.push(format!(
                "<console_output>\n{}\n</console_output>",
                log.logs.join("\n")
            ));
        }
        let body = log.items.join("\n");
        let error = self
            .failure
            .map_or_else(String::new, |error| format!("\nScript error: {error}"));
        let footer = format!("\n</trace>\ntrace file: {}", path.display());
        let lines = log
            .entries
            .iter()
            .map(|entry| entry.rendered.as_str())
            .collect::<Vec<_>>();
        let full_trace = lines.join("\n");

        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let mut file = BufWriter::new(std::fs::File::create(path)?);
        write_record(
            &mut file,
            &json!({"script": self.script, "args": self.args, "stored": self.stored.or(self.save_as), "options": self.options}),
        )?;
        for entry in &log.entries {
            write_record(&mut file, entry)?;
        }
        write_record(
            &mut file,
            &json!({"status": status, "output": format!("{header}\n{body}{error}\n<trace>\n{full_trace}{footer}")}),
        )?;
        file.flush()?;

        let prefix = format!(
            "{header}\n{}{}\n<trace>\n",
            truncate(&body, self.options.max_output_chars),
            truncate(&error, 1600)
        );
        let prefix = truncate(&prefix, MAX_RESULT_CHARS.saturating_sub(len(&footer) + 400));
        let available = MAX_RESULT_CHARS.saturating_sub(len(&prefix) + len(&footer));
        let rendered = if len(&full_trace) <= available {
            full_trace
        } else if let [first, .., last] = lines.as_slice() {
            let omitted = if lines.len() > 2 {
                format!("\n… {} trace lines omitted …\n", lines.len() - 2)
            } else {
                "\n…\n".into()
            };
            if len(&omitted) > available {
                truncate(&full_trace, available)
            } else {
                let half = (available - len(&omitted)) / 2;
                format!("{}{omitted}{}", truncate(first, half), truncate(last, half))
            }
        } else {
            truncate(&full_trace, available)
        };
        Ok(format!("{prefix}{rendered}{footer}"))
    }
}

fn write_record(file: &mut impl Write, value: &impl Serialize) -> Result<(), ToolError> {
    serde_json::to_writer(&mut *file, value)?;
    file.write_all(b"\n")?;
    Ok(())
}
