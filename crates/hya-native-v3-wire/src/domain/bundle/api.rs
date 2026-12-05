//! Bundle API endpoint vocabulary: HTTP methods, scopes, and path templates.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

use serde::{Deserialize, Serialize};

/// Maximum UTF-8 byte length of a path template.
pub const MAX_API_PATH_BYTES: usize = 256;
/// Maximum number of segments in a path template.
pub const MAX_API_PATH_SEGMENTS: usize = 16;
/// Maximum byte length of a path parameter name.
pub const MAX_API_PARAM_NAME_BYTES: usize = 64;
/// Maximum byte length of a concrete request path (below the bundle mount).
pub const MAX_API_REQUEST_PATH_BYTES: usize = 4096;

str_enum! {
    #[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
    #[serde(rename_all = "UPPERCASE")]
    ApiMethod { Get => "GET", Post => "POST", Put => "PUT", Patch => "PATCH", Delete => "DELETE" };

    #[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
    #[serde(rename_all = "snake_case")]
    ApiScope { Session => "session", Global => "global" };
}

impl ApiMethod {
    /// Every supported method, in canonical order.
    pub const ALL: [Self; 5] = [Self::Get, Self::Post, Self::Put, Self::Patch, Self::Delete];
    /// Parse an upper-case method name.
    #[must_use]
    pub fn parse(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|m| m.as_str() == name)
    }
}
impl ApiScope {
    /// Parse a lower-case scope name.
    #[must_use]
    pub fn parse(name: &str) -> Option<Self> {
        [Self::Session, Self::Global]
            .into_iter()
            .find(|s| s.as_str() == name)
    }
}
impl fmt::Display for ApiMethod {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}
impl fmt::Display for ApiScope {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// One segment of a parsed path template.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ApiTemplateSegment {
    /// Literal segment compared byte-for-byte.
    Literal(String),
    /// `{name}` parameter matching any non-empty segment.
    Param(String),
}

/// A validated endpoint path template such as `/items/{id}`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ApiPathTemplate {
    raw: String,
    segments: Vec<ApiTemplateSegment>,
}

impl ApiPathTemplate {
    /// Parse and validate `template`.
    pub fn parse(template: &str) -> Result<Self, String> {
        if template.len() > MAX_API_PATH_BYTES {
            return Err(format!("must be at most {MAX_API_PATH_BYTES} bytes"));
        }
        let Some(rest) = template.strip_prefix('/') else {
            return Err("must start with `/`".into());
        };
        if rest.is_empty() {
            return Err("must name at least one segment".into());
        }
        let (mut segments, mut params) = (Vec::new(), BTreeSet::new());
        for seg in rest.split('/') {
            if segments.len() == MAX_API_PATH_SEGMENTS {
                return Err(format!(
                    "must have at most {MAX_API_PATH_SEGMENTS} segments"
                ));
            }
            if seg.is_empty() {
                return Err("must not contain empty segments or a trailing `/`".into());
            }
            if let Some(name) = seg.strip_prefix('{').and_then(|s| s.strip_suffix('}')) {
                if name.len() > MAX_API_PARAM_NAME_BYTES
                    || !name
                        .bytes()
                        .next()
                        .is_some_and(|b| b.is_ascii_alphabetic() || b == b'_')
                    || !name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
                {
                    return Err(format!(
                        "parameter `{{{name}}}` must be named `[A-Za-z_][A-Za-z0-9_]*` (at most {MAX_API_PARAM_NAME_BYTES} bytes)"
                    ));
                }
                if !params.insert(name) {
                    return Err(format!("parameter `{{{name}}}` appears more than once"));
                }
                segments.push(ApiTemplateSegment::Param(name.into()));
            } else if seg != "."
                && seg != ".."
                && seg
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
            {
                segments.push(ApiTemplateSegment::Literal(seg.into()));
            } else {
                return Err(format!(
                    "segment `{seg}` must be a `[A-Za-z0-9._-]+` literal (not `.` or `..`) or a whole-segment `{{name}}` parameter"
                ));
            }
        }
        Ok(Self {
            raw: template.into(),
            segments,
        })
    }

    /// The template text as declared.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.raw
    }
    /// Parsed segments.
    #[must_use]
    pub fn segments(&self) -> &[ApiTemplateSegment] {
        &self.segments
    }

    /// Whether some concrete path matches both `self` and `other`.
    #[must_use]
    pub fn overlaps(&self, other: &Self) -> bool {
        self.segments.len() == other.segments.len()
            && self.segments.iter().zip(&other.segments).all(|p| match p {
                (ApiTemplateSegment::Literal(a), ApiTemplateSegment::Literal(b)) => a == b,
                _ => true,
            })
    }

    /// Match percent-decoded request `segments`, returning parameter bindings.
    #[must_use]
    pub fn match_segments(&self, segments: &[String]) -> Option<BTreeMap<String, String>> {
        if segments.len() != self.segments.len() {
            return None;
        }
        let mut params = BTreeMap::new();
        for (tpl, actual) in self.segments.iter().zip(segments) {
            match tpl {
                ApiTemplateSegment::Literal(lit) if lit == actual => {}
                ApiTemplateSegment::Param(name) if !actual.is_empty() => {
                    params.insert(name.clone(), actual.clone());
                }
                _ => return None,
            }
        }
        Some(params)
    }
}

impl fmt::Display for ApiPathTemplate {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.raw)
    }
}

/// Split a concrete request path into percent-decoded segments.
pub fn split_request_path(path: &str) -> Result<Vec<String>, String> {
    if path.len() > MAX_API_REQUEST_PATH_BYTES {
        return Err(format!(
            "path must be at most {MAX_API_REQUEST_PATH_BYTES} bytes"
        ));
    }
    let Some(rest) = path.strip_prefix('/') else {
        return Err("path must start with `/`".into());
    };
    if path.contains(['?', '#']) {
        return Err("path must not contain `?` or `#`".into());
    }
    rest.split('/').map(percent_decode).collect()
}

fn percent_decode(seg: &str) -> Result<String, String> {
    let hex = |b: u8| match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    };
    let (bytes, mut out, mut i) = (seg.as_bytes(), Vec::with_capacity(seg.len()), 0);
    while i < bytes.len() {
        if bytes[i] == b'%' {
            let (Some(h), Some(l)) = (
                bytes.get(i + 1).copied().and_then(hex),
                bytes.get(i + 2).copied().and_then(hex),
            ) else {
                return Err(format!("invalid percent escape in path segment `{seg}`"));
            };
            out.push(h << 4 | l);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out)
        .map_err(|_| format!("path segment `{seg}` is not UTF-8 after percent-decoding"))
}
