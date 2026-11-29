//! Bundle-contributed `hya` CLI commands (`cli:` in `bundle.yaml`, ADR-0040).
//!
//! A bundle declares commands with their arguments; the `hya` binary adds
//! them to its command line when the bundle is enabled and routes each
//! invocation to the bundle's driver or BundleApi endpoint. An api route with
//! `database: true` runs against `--db`, through the server that owns it when
//! one does; one with `database: read` only reads `--db`, without claiming it.

use serde::{Deserialize, Serialize};

/// One CLI contribution.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct CliCommand {
    /// `command` adds `hya <name>`; `prompt` claims `hya -p/--prompt` and adds
    /// its arguments as top-level flags.
    #[serde(default, skip_serializing_if = "CliCommandKind::is_command")]
    pub kind: CliCommandKind,
    /// Subcommand name (`kind: command` only).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// One-line help text.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub about: String,
    /// Route: this bundle's driver of that name (`<bundle-id>:<driver>`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub driver: Option<String>,
    /// Route: this bundle's BundleApi endpoint of that id.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api: Option<String>,
    /// Arguments, in help order.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub args: Vec<CliArg>,
    /// How the `api` route uses `--db` (default: not at all, an in-memory
    /// store).
    #[serde(default, skip_serializing_if = "CliDatabase::is_none")]
    pub database: CliDatabase,
    /// `database` routes only: refusals when the call would go through the
    /// owning server, checked in order; the first set one exits 75.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub routed_refuse: Vec<CliRoutedRefusal>,
    /// Nested subcommands; a command with subcommands has no route itself.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub subcommands: Vec<CliCommand>,
}

/// [`CliCommand::database`]: `false` (default), `true`, or `read`.
#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(from = "DatabaseRepr", into = "DatabaseRepr")]
pub enum CliDatabase {
    /// `false`: a headless in-memory store.
    #[default]
    None,
    /// `true`: claim `--db`, or go through the server that owns it.
    Write,
    /// `read`: never claim or route; resolve the working directory's Project
    /// from an existing `--db` opened read-only, and run on an in-memory
    /// store with the offline provider.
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
    fn from(repr: DatabaseRepr) -> Self {
        match repr {
            DatabaseRepr::Flag(false) => Self::None,
            DatabaseRepr::Flag(true) => Self::Write,
            DatabaseRepr::Mode(DatabaseMode::Read) => Self::Read,
        }
    }
}

impl From<CliDatabase> for DatabaseRepr {
    fn from(database: CliDatabase) -> Self {
        match database {
            CliDatabase::None => Self::Flag(false),
            CliDatabase::Write => Self::Flag(true),
            CliDatabase::Read => Self::Mode(DatabaseMode::Read),
        }
    }
}

/// What a [`CliCommand`] adds to the command line.
#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CliCommandKind {
    /// `hya <name> …`.
    #[default]
    Command,
    /// `hya -p <PROMPT> …`.
    Prompt,
}

impl CliCommandKind {
    fn is_command(&self) -> bool {
        *self == Self::Command
    }
}

/// One argument of a [`CliCommand`]. Without `long` or `short` it is positional.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct CliArg {
    /// Key of the parsed value in the route's JSON arguments.
    pub id: String,
    /// `--long` flag name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub long: Option<String>,
    /// `-s` flag letter.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub short: Option<char>,
    /// Value type.
    #[serde(default, skip_serializing_if = "CliValue::is_string")]
    pub value: CliValue,
    /// Whether the argument must be given.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub required: bool,
    /// Default value, as typed on the command line.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default: Option<String>,
    /// Help text.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub help: String,
    /// Placeholder shown in help (`<VALUE_NAME>`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub value_name: Option<String>,
    /// Extra `--long` names.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub aliases: Vec<String>,
    /// Ids of arguments that may not be given together with this one.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub conflicts_with: Vec<String>,
}

/// JSON type of a parsed [`CliArg`].
#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CliValue {
    /// A string.
    #[default]
    String,
    /// An unsigned 32-bit integer.
    Integer,
    /// A boolean switch that takes no value.
    Flag,
    /// A repeatable string (`--x a --x b` → `["a", "b"]`).
    List,
    /// An existing Session id (`database` routes only): a Session-scope
    /// endpoint is called for it instead of a new Session.
    Session,
}

impl CliValue {
    fn is_string(&self) -> bool {
        *self == Self::String
    }
}

/// One [`CliCommand::routed_refuse`] entry: exactly one of `arg` or `flag`.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct CliRoutedRefusal {
    /// Refuse when this argument of the command is given.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub arg: Option<String>,
    /// Refuse when this global flag is given.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub flag: Option<CliGlobalFlag>,
    /// Why the server cannot take the call, completing "…, and <reason>".
    pub reason: String,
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
