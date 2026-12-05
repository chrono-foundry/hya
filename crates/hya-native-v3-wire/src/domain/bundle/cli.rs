//! Bundle-contributed `hya` CLI commands (`cli:` in `bundle.yaml`, ADR-0040).

use serde::{Deserialize, Serialize};

pub_struct! {
    #[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)] #[serde(deny_unknown_fields)]
    CliCommand {
        name: String,
        #[serde(default, skip_serializing_if = "Vec::is_empty")] parent: Vec<String>,
        #[serde(default, skip_serializing_if = "String::is_empty")] about: String,
        #[serde(default, skip_serializing_if = "Option::is_none")] driver: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")] api: Option<String>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")] args: Vec<CliArg>,
        #[serde(default, skip_serializing_if = "CliDatabase::is_none")] database: CliDatabase,
        #[serde(default, skip_serializing_if = "Vec::is_empty")] routed_refuse: Vec<CliRoutedRefusal>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")] subcommands: Vec<CliCommand>,
    };
    #[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)] #[serde(deny_unknown_fields)]
    CliArg {
        id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")] long: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")] short: Option<char>,
        #[serde(default, skip_serializing_if = "CliValue::is_string")] value: CliValue,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")] required: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")] default: Option<String>,
        #[serde(default, skip_serializing_if = "String::is_empty")] help: String,
        #[serde(default, skip_serializing_if = "Option::is_none")] value_name: Option<String>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")] aliases: Vec<String>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")] conflicts_with: Vec<String>,
    };
    #[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)] #[serde(deny_unknown_fields)]
    CliRoutedRefusal {
        #[serde(default, skip_serializing_if = "Option::is_none")] arg: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")] flag: Option<CliGlobalFlag>,
        reason: String,
    };
}

/// [`CliCommand::database`]: `false` (default), `true`, or `read`.
#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(from = "DatabaseRepr", into = "DatabaseRepr")]
pub enum CliDatabase {
    /// Headless in-memory store.
    #[default]
    None,
    /// Claim `--db`, or route through owning server.
    Write,
    /// Open `--db` read-only for Project lookup.
    Read,
}

impl CliDatabase {
    fn is_none(&self) -> bool {
        *self == Self::None
    }
}

#[derive(Clone, Copy, Deserialize, Serialize)]
#[serde(untagged)]
enum DatabaseRepr {
    Flag(bool),
    Mode(DatabaseMode),
}
#[derive(Clone, Copy, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
enum DatabaseMode {
    Read,
}

impl From<DatabaseRepr> for CliDatabase {
    fn from(r: DatabaseRepr) -> Self {
        match r {
            DatabaseRepr::Flag(false) => Self::None,
            DatabaseRepr::Flag(true) => Self::Write,
            DatabaseRepr::Mode(DatabaseMode::Read) => Self::Read,
        }
    }
}
impl From<CliDatabase> for DatabaseRepr {
    fn from(d: CliDatabase) -> Self {
        match d {
            CliDatabase::None => Self::Flag(false),
            CliDatabase::Write => Self::Flag(true),
            CliDatabase::Read => Self::Mode(DatabaseMode::Read),
        }
    }
}

/// JSON type of a parsed [`CliArg`].
#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CliValue {
    /// String.
    #[default]
    String,
    /// Unsigned 32-bit integer.
    Integer,
    /// Boolean flag.
    Flag,
    /// Repeatable string list.
    List,
    /// Existing session id.
    Session,
}
impl CliValue {
    fn is_string(&self) -> bool {
        *self == Self::String
    }
}

/// A global `hya` flag a [`CliRoutedRefusal`] can name.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CliGlobalFlag {
    /// `--pure`.
    Pure,
    /// `--yolo`.
    Yolo,
}
