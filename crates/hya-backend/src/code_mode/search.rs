//! `searchTools()`: BM25 over each callable tool's name, description, and
//! argument text, with tools named exactly by a query term ranked first.
//! The index is built per script from the tools it may call; a few hundred
//! short documents rank in microseconds, so nothing is cached.

use std::collections::HashMap;

use crate::tool::{NAMESPACE_SEPARATOR, declaration::identifier};
use hya_native_v3_wire::domain::ToolSchema;
use serde_json::Value;

const K1: f64 = 1.2;
const B: f64 = 0.75;

pub(crate) struct Index {
    docs: Vec<Doc>,
    frequency: HashMap<String, usize>,
    average: f64,
}

struct Doc {
    terms: HashMap<String, usize>,
    length: usize,
    /// Lowercase spellings that name this tool exactly. The part after the
    /// namespace counts only with several words: `get_issue`, not `search`,
    /// which a query also uses as a plain word.
    names: Vec<String>,
    /// `mcp__server` for `mcp__server__tool`, normalized.
    namespace: Option<String>,
}

impl Index {
    pub(crate) fn new(schemas: &[ToolSchema]) -> Self {
        let docs = schemas.iter().map(Doc::new).collect::<Vec<_>>();
        let mut frequency = HashMap::new();
        for doc in &docs {
            for term in doc.terms.keys() {
                *frequency.entry(term.clone()).or_insert(0) += 1;
            }
        }
        let average =
            docs.iter().map(|doc| doc.length).sum::<usize>() as f64 / docs.len().max(1) as f64;
        Self {
            docs,
            frequency,
            average,
        }
    }

    /// Indexes of the tools that match `query`, best first, at most `limit`.
    pub(crate) fn search(&self, query: &str, limit: usize, namespace: Option<&str>) -> Vec<usize> {
        let namespace = namespace.map(normalize);
        let candidates = |index: &usize| {
            namespace
                .as_ref()
                .is_none_or(|wanted| self.docs[*index].in_namespace(wanted))
        };
        let mut ranked = Vec::new();
        for word in query
            .split(|c: char| c.is_whitespace() || c == ',')
            .map(normalize)
        {
            for index in (0..self.docs.len()).filter(candidates) {
                if self.docs[index].names.contains(&word) && !ranked.contains(&index) {
                    ranked.push(index);
                }
            }
        }
        let mut terms = tokens(query);
        terms.sort_unstable();
        terms.dedup();
        let mut scored = (0..self.docs.len())
            .filter(candidates)
            .filter(|index| !ranked.contains(index))
            .map(|index| (index, self.score(&self.docs[index], &terms)))
            .filter(|(_, score)| *score > 0.0)
            .collect::<Vec<_>>();
        scored.sort_by(|a, b| b.1.total_cmp(&a.1).then(a.0.cmp(&b.0)));
        ranked.extend(scored.into_iter().map(|(index, _)| index));
        ranked.truncate(limit);
        ranked
    }

    /// Indexes of the tools of `namespace` (`mcp__github` or `github`), in order.
    pub(crate) fn members(&self, namespace: &str) -> Vec<usize> {
        let wanted = normalize(namespace);
        (0..self.docs.len())
            .filter(|index| self.docs[*index].in_namespace(&wanted))
            .collect()
    }

    fn score(&self, doc: &Doc, terms: &[String]) -> f64 {
        let count = self.docs.len() as f64;
        terms
            .iter()
            .filter_map(|term| {
                let tf = *doc.terms.get(term)? as f64;
                let df = self.frequency[term] as f64;
                let idf = (1.0 + (count - df + 0.5) / (df + 0.5)).ln();
                let norm = K1 * (1.0 - B + B * doc.length as f64 / self.average);
                Some(idf * tf * (K1 + 1.0) / (tf + norm))
            })
            .sum()
    }
}

impl Doc {
    fn new(schema: &ToolSchema) -> Self {
        let name = schema.name.as_str();
        let mut text = vec![name.to_owned(), schema.description.clone()];
        argument_text(&schema.input_schema, &mut text);
        let mut terms = HashMap::new();
        let mut length = 0;
        for term in text.iter().flat_map(|part| tokens(part)) {
            *terms.entry(term).or_insert(0) += 1;
            length += 1;
        }
        let mut names = vec![normalize(name), normalize(&identifier(name))];
        let local = normalize(name.rsplit(NAMESPACE_SEPARATOR).next().unwrap_or(name));
        if local.contains('_') {
            names.push(local);
        }
        Self {
            terms,
            length,
            names,
            namespace: name
                .rsplit_once(NAMESPACE_SEPARATOR)
                .map(|(namespace, _)| normalize(namespace)),
        }
    }
}

impl Doc {
    fn in_namespace(&self, wanted: &str) -> bool {
        self.namespace
            .as_ref()
            .is_some_and(|ns| ns == wanted || ns.strip_prefix("mcp__") == Some(wanted))
    }
}

/// Property names, descriptions, and string enum values, recursively.
fn argument_text(schema: &Value, out: &mut Vec<String>) {
    match schema {
        Value::Object(map) => {
            if let Some(Value::Object(properties)) = map.get("properties") {
                out.extend(properties.keys().cloned());
            }
            if let Some(Value::String(description)) = map.get("description") {
                out.push(description.clone());
            }
            if let Some(Value::Array(values)) = map.get("enum") {
                out.extend(values.iter().filter_map(Value::as_str).map(str::to_owned));
            }
            // Strings were taken above; nested schemas hold the rest.
            map.values().for_each(|value| argument_text(value, out));
        }
        Value::Array(items) => items.iter().for_each(|item| argument_text(item, out)),
        _ => {}
    }
}

fn normalize(name: &str) -> String {
    name.trim().to_ascii_lowercase().replace('-', "_")
}

/// Lowercase alphanumeric runs, split at `camelCase` boundaries too.
fn tokens(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut current = String::new();
    let mut previous_lower = false;
    for ch in text.chars() {
        if ch.is_alphanumeric() {
            if ch.is_uppercase() && previous_lower && !current.is_empty() {
                out.push(std::mem::take(&mut current));
            }
            previous_lower = ch.is_lowercase() || ch.is_ascii_digit();
            current.extend(ch.to_lowercase());
        } else {
            previous_lower = false;
            if !current.is_empty() {
                out.push(std::mem::take(&mut current));
            }
        }
    }
    if !current.is_empty() {
        out.push(current);
    }
    out
}

/// The first paragraph of a description, cut at 300 characters.
pub(crate) fn summary(description: &str) -> String {
    let first = description.trim().split("\n\n").next().unwrap_or_default();
    let first = first.split_whitespace().collect::<Vec<_>>().join(" ");
    match first.char_indices().nth(300) {
        Some((at, _)) => format!("{}…", &first[..at]),
        None => first,
    }
}
