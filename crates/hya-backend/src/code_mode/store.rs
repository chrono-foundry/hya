use std::io::{ErrorKind, Write};
use std::path::Path;

use crate::tool::ToolError;
use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::code_mode::{input, trace};

#[derive(Deserialize, Serialize)]
pub(crate) struct Metadata {
    name: String,
    description: String,
    saved_ms: u64,
    runs: u64,
    last_run_ms: u64,
    last_status: String,
    #[serde(default)]
    last_error: String,
}

fn read_metadata(path: &Path) -> Result<Metadata, ToolError> {
    Ok(serde_json::from_reader(std::io::BufReader::new(
        std::fs::File::open(path)?,
    ))?)
}

fn all(dir: &Path) -> Result<Vec<Metadata>, ToolError> {
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error.into()),
    };
    let mut paths = Vec::new();
    for entry in entries {
        let path = entry?.path();
        if path.extension().is_some_and(|ext| ext == "json") {
            paths.push(path);
        }
    }
    paths.sort();
    paths.iter().map(|path| read_metadata(path)).collect()
}

pub(crate) fn list(dir: &Path) -> Result<String, ToolError> {
    let summary = all(dir)?
        .into_iter()
        .map(|metadata| {
            let mut item = json!({
                "name": metadata.name,
                "description": metadata.description,
                "saved_ms": metadata.saved_ms,
                "runs": metadata.runs,
                "last_status": metadata.last_status,
            });
            if metadata.last_status == "failed" {
                item["last_error"] = json!(trace::truncate(&metadata.last_error, 200));
            }
            item
        })
        .collect::<Vec<_>>();
    Ok(format!(
        "Stored scripts:\n{}",
        serde_json::to_string(&summary)?
    ))
}

pub(crate) fn load(dir: &Path, name: &str) -> Result<(String, Metadata), ToolError> {
    let scripts = all(dir)?;
    let mut scripts = scripts;
    if let Some(index) = scripts.iter().position(|entry| entry.name == name) {
        let script = std::fs::read_to_string(dir.join(format!("{name}.js")))?;
        let metadata = scripts.remove(index);
        return Ok((script, metadata));
    }
    let names = scripts
        .into_iter()
        .map(|metadata| metadata.name)
        .collect::<Vec<_>>();
    let known = if names.is_empty() {
        "(none)".into()
    } else {
        names.join(", ")
    };
    Err(ToolError::Other(format!(
        "Unknown script: {name}. Stored scripts: {known}"
    )))
}

fn write(dir: &Path, file: &str, contents: &[u8]) -> Result<(), ToolError> {
    let mut tmp = tempfile::NamedTempFile::new_in(dir)?;
    tmp.write_all(contents)?;
    tmp.persist(dir.join(file))
        .map_err(|failure| failure.error)?;
    Ok(())
}

pub(crate) fn record(
    dir: &Path,
    name: &str,
    save: Option<&str>,
    failure: Option<&str>,
) -> Result<(), ToolError> {
    let filename = format!("{name}.json");
    let now = trace::now_ms();
    let mut metadata = match save {
        Some(script) => {
            let first = script.split('\n').next().unwrap_or_default();
            let description = if input::options_payload(first).is_some() {
                ""
            } else {
                first.trim_start().strip_prefix("//").map_or("", str::trim)
            };
            std::fs::create_dir_all(dir)?;
            write(dir, &format!("{name}.js"), script.as_bytes())?;
            Metadata {
                name: name.into(),
                description: description.into(),
                saved_ms: now,
                runs: 0,
                last_run_ms: now,
                last_status: String::new(),
                last_error: String::new(),
            }
        }
        None => read_metadata(&dir.join(&filename))?,
    };
    metadata.runs += 1;
    metadata.last_run_ms = now;
    metadata.last_status = trace::status(failure).into();
    metadata.last_error = failure.unwrap_or_default().into();
    let mut data = serde_json::to_vec(&metadata)?;
    data.push(b'\n');
    write(dir, &filename, &data)
}
