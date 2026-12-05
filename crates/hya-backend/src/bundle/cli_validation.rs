//! Validation and reserved-flag guards for bundle-contributed `hya` CLI
//! commands (`cli:` in `bundle.yaml`, ADR-0040).
//!
//! The wire/model types (`CliCommand`, `CliArg`, `CliDatabase`, `CliValue`,
//! `CliRoutedRefusal`, `CliGlobalFlag`) live in `hya_native_v3_wire::domain::bundle` and are
//! re-exported from the crate root.

use std::collections::BTreeSet;

use crate::bundle::{BundleError, CliCommand, CliDatabase, CliValue};

/// Reserved long flag names owned by `hya` core that bundle CLI arguments
/// may never shadow or mask.
pub const RESERVED_LONG_FLAGS: &[&str] = &[
    "help", "version", "config", "profile", "trust", "model", "effort", "yolo", "bare", "bundles",
    "pure", "db",
];

/// Reserved short flag letters owned by `hya` core that bundle CLI arguments
/// may never shadow or mask.
pub const RESERVED_SHORT_FLAGS: &[char] = &['h', 'V', 'm'];

/// Whether `long` is a reserved `hya` core flag name.
#[must_use]
pub fn is_reserved_long_flag(long: &str) -> bool {
    RESERVED_LONG_FLAGS.contains(&long)
}

/// Whether `short` is a reserved `hya` core short flag letter.
#[must_use]
pub fn is_reserved_short_flag(short: char) -> bool {
    RESERVED_SHORT_FLAGS.contains(&short)
}

fn valid_command_name(name: &str) -> bool {
    valid_name(name) && name != "help"
}

/// Validate a bundle's `cli:` section.
///
/// # Errors
/// [`BundleError::InvalidManifest`] on a malformed contribution.
pub fn validate_cli(
    bundle_id: &str,
    commands: &[CliCommand],
    api_ids: &BTreeSet<&str>,
    native: bool,
) -> Result<(), BundleError> {
    let invalid = |detail: String| BundleError::InvalidManifest {
        source_name: bundle_id.to_string(),
        detail,
    };
    let mut paths: BTreeSet<Vec<&str>> = BTreeSet::new();
    for command in commands {
        let mut full_path: Vec<&str> = command.parent.iter().map(String::as_str).collect();
        full_path.push(command.name.as_str());
        if !paths.insert(full_path.clone()) {
            return Err(invalid(format!(
                "duplicate cli command `{}`",
                full_path.join(" ")
            )));
        }
        validate_command(command, api_ids, native, &invalid, true)?;
    }
    Ok(())
}

fn validate_command(
    command: &CliCommand,
    api_ids: &BTreeSet<&str>,
    native: bool,
    invalid: &dyn Fn(String) -> BundleError,
    top: bool,
) -> Result<(), BundleError> {
    let label = command.name.as_str();
    if !valid_command_name(label) {
        return Err(invalid(format!(
            "cli command name `{label}` must match `[a-z][a-z0-9-]*` and not be `help`"
        )));
    }
    if !top && !command.parent.is_empty() {
        return Err(invalid(format!(
            "cli command `{label}`: `parent` is only valid on top-level `cli:` entries"
        )));
    }
    for segment in &command.parent {
        if !valid_command_name(segment) {
            return Err(invalid(format!(
                "cli command `{label}`: parent segment `{segment}` must match `[a-z][a-z0-9-]*` and not be `help`"
            )));
        }
    }
    let routes = usize::from(command.driver.is_some()) + usize::from(command.api.is_some());
    match (command.subcommands.is_empty(), routes) {
        (true, 1) | (false, 0) => {}
        (true, _) => {
            return Err(invalid(format!(
                "cli command `{label}` needs exactly one of `driver` or `api`"
            )));
        }
        (false, _) => {
            return Err(invalid(format!(
                "cli command `{label}` has subcommands, so it has no route of its own"
            )));
        }
    }
    if !command.subcommands.is_empty() && !command.args.is_empty() {
        return Err(invalid(format!(
            "cli command `{label}` has subcommands, so it cannot declare `args` of its own"
        )));
    }
    if command.driver.is_some() && !native {
        return Err(invalid(format!(
            "cli command `{label}` routes to a driver, which needs `runtime.kind: native`"
        )));
    }
    if let Some(api) = &command.api
        && !native
        && !api_ids.contains(api.as_str())
    {
        return Err(invalid(format!(
            "cli command `{label}` routes to undeclared api `{api}`"
        )));
    }
    let sessions = command
        .args
        .iter()
        .filter(|arg| arg.value == CliValue::Session)
        .count();
    if command.database != CliDatabase::Write && (sessions > 0 || !command.routed_refuse.is_empty())
    {
        return Err(invalid(format!(
            "cli command `{label}`: `value: session` and `routed_refuse` need `database: true`"
        )));
    }
    if command.database != CliDatabase::None && (command.api.is_none() || sessions > 1) {
        return Err(invalid(format!(
            "cli command `{label}`: `database` needs an `api` route and at most one `value: session` argument"
        )));
    }
    let mut ids = BTreeSet::new();
    let mut longs = BTreeSet::new();
    let mut shorts = BTreeSet::new();
    for arg in &command.args {
        if !valid_name(&arg.id.replace('_', "-")) || !ids.insert(arg.id.as_str()) {
            return Err(invalid(format!(
                "cli command `{label}`: invalid or duplicate argument id `{}`",
                arg.id
            )));
        }
        for long in arg.long.iter().chain(&arg.aliases) {
            if is_reserved_long_flag(long) {
                return Err(invalid(format!(
                    "cli command `{label}`: flag `--{long}` is reserved by hya core"
                )));
            }
            if !valid_name(long) || !longs.insert(long.as_str()) {
                return Err(invalid(format!(
                    "cli command `{label}`: invalid or duplicate flag `--{long}`"
                )));
            }
        }
        if let Some(short) = arg.short {
            if is_reserved_short_flag(short) {
                return Err(invalid(format!(
                    "cli command `{label}`: short flag `-{short}` is reserved by hya core"
                )));
            }
            if !short.is_ascii_alphanumeric() || !shorts.insert(short) {
                return Err(invalid(format!(
                    "cli command `{label}`: invalid or duplicate short flag `-{short}`"
                )));
            }
        }
        if arg.value == CliValue::Flag && (arg.default.is_some() || arg.required) {
            return Err(invalid(format!(
                "cli command `{label}`: flag `{}` takes no default and is never required",
                arg.id
            )));
        }
    }
    for arg in &command.args {
        if let Some(other) = arg
            .conflicts_with
            .iter()
            .find(|other| !ids.contains(other.as_str()))
        {
            return Err(invalid(format!(
                "cli command `{label}`: `{}` conflicts with unknown argument `{other}`",
                arg.id
            )));
        }
    }
    for refusal in &command.routed_refuse {
        let known = match (&refusal.arg, refusal.flag) {
            (Some(arg), None) => ids.contains(arg.as_str()),
            (None, Some(_)) => true,
            _ => false,
        };
        if !known || refusal.reason.is_empty() {
            return Err(invalid(format!(
                "cli command `{label}`: each `routed_refuse` entry names one known `arg` or one `flag`, with a `reason`"
            )));
        }
    }
    let mut sub_names = BTreeSet::new();
    for sub in &command.subcommands {
        if !sub_names.insert(sub.name.as_str()) {
            return Err(invalid(format!(
                "cli command `{label}` has duplicate subcommands"
            )));
        }
        validate_command(sub, api_ids, native, invalid, false)?;
    }
    Ok(())
}

fn valid_name(name: &str) -> bool {
    let mut chars = name.chars();
    chars.next().is_some_and(|c| c.is_ascii_lowercase())
        && chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
        && name.len() <= 64
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;

    fn parse(yaml: &str) -> Vec<CliCommand> {
        serde_norway::from_str(yaml).unwrap()
    }

    #[test]
    fn accepts_commands_parent_mounts_and_nested_subcommands() {
        let commands = parse(
            r#"
- name: loop
  about: Loop mode
  driver: loop
  args:
    - { id: target, required: true }
    - { id: while, long: while, conflicts_with: [until] }
    - { id: until, long: until }
    - { id: max_iterations, long: max-iterations, value: integer }
- name: goal
  about: Goal mode
  driver: goal
  args:
    - { id: prompt, required: true, value_name: GOAL }
    - { id: max_iterations, long: max-iterations, value: integer, default: "6" }
- name: summarize
  parent: [session]
  about: Summarize a session
  api: summarize
  database: true
  args:
    - { id: session, long: session, value: session, required: true }
- name: workflow
  subcommands:
    - { name: list, api: list, database: read, args: [{ id: json, long: json, value: flag }] }
    - name: run
      api: run
      database: true
      args:
        - { id: session, long: session, value: session }
        - { id: revision, long: revision }
      routed_refuse:
        - { arg: revision, reason: "`--revision` cannot be sent to it" }
        - { flag: yolo, reason: "--yolo cannot apply to it" }
"#,
        );
        validate_cli("acme/demo", &commands, &BTreeSet::new(), true).unwrap();
        let workflow = &commands[3].subcommands;
        assert_eq!(
            [
                workflow[0].database,
                workflow[1].database,
                commands[0].database
            ],
            [CliDatabase::Read, CliDatabase::Write, CliDatabase::None]
        );
        assert_eq!(commands[2].parent, vec!["session"]);
        let round_trip: Vec<CliCommand> =
            serde_norway::from_str(&serde_norway::to_string(&commands).unwrap()).unwrap();
        assert_eq!(round_trip, commands);
    }

    #[test]
    fn rejects_malformed_contributions_and_reserved_flags() {
        let cases = [
            ("- { name: Loop, driver: loop }", true),
            ("- { name: help, driver: loop }", true),
            ("- { name: loop }", true),
            ("- { name: loop, driver: a, api: b }", true),
            ("- { name: loop, driver: loop }", false),
            ("- { name: loop, api: missing }", false),
            ("- { name: a, driver: d }\n- { name: a, driver: d }", true),
            (
                "- { name: a, parent: [session], driver: d }\n- { name: a, parent: [session], driver: d }",
                true,
            ),
            ("- { name: a, parent: [Bad], driver: d }", true),
            ("- { name: a, parent: [help], driver: d }", true),
            (
                "- { name: g, subcommands: [{ name: a, parent: [session], driver: d }] }",
                true,
            ),
            (
                "- { name: g, args: [{ id: x, long: x }], subcommands: [{ name: a, driver: d }] }",
                true,
            ),
            (
                "- { name: a, driver: d, args: [{ id: x, long: config }] }",
                true,
            ),
            (
                "- { name: a, driver: d, args: [{ id: x, long: profile }] }",
                true,
            ),
            (
                "- { name: a, driver: d, args: [{ id: x, long: trust }] }",
                true,
            ),
            (
                "- { name: a, driver: d, args: [{ id: x, long: model }] }",
                true,
            ),
            (
                "- { name: a, driver: d, args: [{ id: x, long: bare }] }",
                true,
            ),
            (
                "- { name: a, driver: d, args: [{ id: x, long: db }] }",
                true,
            ),
            (
                "- { name: a, driver: d, args: [{ id: x, short: m }] }",
                true,
            ),
            (
                "- { name: a, driver: d, args: [{ id: x, long: ok, aliases: [yolo] }] }",
                true,
            ),
            (
                "- { name: a, driver: d, args: [{ id: x, short: q }, { id: y, short: q }] }",
                true,
            ),
            (
                "- { name: a, driver: d, args: [{ id: x, long: x, conflicts_with: [y] }] }",
                true,
            ),
            (
                "- { name: a, driver: d, args: [{ id: f, long: f, value: flag, required: true }] }",
                true,
            ),
            ("- { name: a, driver: d, database: true }", true),
            ("- { name: a, driver: d, database: read }", true),
            (
                "- { name: a, api: a, database: read, args: [{ id: s, long: s, value: session }] }",
                true,
            ),
            (
                "- { name: a, api: a, database: read, routed_refuse: [{ flag: yolo, reason: r }] }",
                true,
            ),
            (
                "- { name: a, api: a, args: [{ id: s, long: s, value: session }] }",
                true,
            ),
            (
                "- { name: a, api: a, database: true, args: [{ id: s, long: s, value: session }, { id: t, long: t, value: session }] }",
                true,
            ),
            (
                "- { name: a, api: a, routed_refuse: [{ flag: yolo, reason: r }] }",
                true,
            ),
            (
                "- { name: a, api: a, database: true, routed_refuse: [{ arg: missing, reason: r }] }",
                true,
            ),
            (
                "- { name: a, api: a, database: true, args: [{ id: x, long: x }], routed_refuse: [{ arg: x, flag: yolo, reason: r }] }",
                true,
            ),
            (
                "- { name: a, api: a, database: true, routed_refuse: [{ flag: yolo, reason: \"\" }] }",
                true,
            ),
        ];
        assert!(
            serde_norway::from_str::<Vec<CliCommand>>("- { name: a, api: a, database: write }")
                .is_err()
        );
        for (yaml, native) in cases {
            assert!(
                validate_cli("acme/demo", &parse(yaml), &BTreeSet::new(), native).is_err(),
                "{yaml}"
            );
        }
    }
}
