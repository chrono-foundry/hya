//! `hya` commands contributed by enabled bundles (`cli:` in `bundle.yaml`,
//! ADR-0040): built into the command line at startup at arbitrary namespace
//! positions (`parent: [...]`, or top-level when empty) without shadowing core
//! or other bundle commands or reserved flags, and prefixed with
//! `[from: <vendor/name>]` in `--help` output.

use std::collections::BTreeMap;
use std::ffi::OsString;

use crate::app::CliContribution;
use crate::bundle::{
    CliArg, CliCommand, CliDatabase, CliGlobalFlag, CliRoutedRefusal, CliValue,
    is_reserved_long_flag, is_reserved_short_flag,
};
use anyhow::Context as _;
use clap::{
    Arg, ArgAction, ArgMatches, Command as ClapCommand, CommandFactory, FromArgMatches, Parser as _,
};
use serde_json::{Map, Value};

use crate::cli_args::{Cli, FlagCaps};

/// Where a parsed bundle command goes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Route {
    /// The driver `<bundle-id>:<driver>`.
    Driver(String),
    /// The BundleApi endpoint `api` of `bundle`; on `--db` with `database`.
    Api {
        bundle: String,
        api: String,
        database: Option<Database>,
    },
}

/// A `database: true` or `database: read` api route.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Database {
    /// Full mounted command label, for messages (`hya <command>: …`).
    pub(crate) command: String,
    /// `database: read`: never claim `--db` or route to its server.
    pub(crate) read: bool,
    /// Id of the `value: session` argument.
    session_arg: Option<String>,
    refuse: Vec<CliRoutedRefusal>,
}

impl Database {
    /// The Session id the arguments name, as typed.
    pub(crate) fn session<'a>(&self, args: &'a Value) -> Option<&'a str> {
        self.session_arg
            .as_ref()
            .and_then(|id| args[id.as_str()].as_str())
    }

    /// The reason of the first `routed_refuse` entry that is set.
    pub(crate) fn refusal(&self, args: &Value, cli: &Cli) -> Option<&str> {
        self.refuse
            .iter()
            .find(|refusal| match (&refusal.arg, refusal.flag) {
                (Some(arg), _) => match &args[arg.as_str()] {
                    Value::Null | Value::Bool(false) => false,
                    Value::Array(list) => !list.is_empty(),
                    _ => true,
                },
                (None, Some(CliGlobalFlag::Pure)) => cli.pure,
                (None, Some(CliGlobalFlag::Yolo)) => cli.yolo,
                (None, None) => false,
            })
            .map(|refusal| refusal.reason.as_str())
    }
}

impl Route {
    /// Short name used in error prefixes (`goal error: …`).
    pub(crate) fn label(&self) -> &str {
        match self {
            Self::Driver(name) => name
                .rsplit_once(':')
                .map_or(name.as_str(), |(_, local)| local),
            Self::Api { api, .. } => api,
        }
    }

    /// Which shared `Cli` flags this route honors.
    pub(crate) fn flag_caps(&self) -> FlagCaps {
        match self {
            Self::Driver(_) => FlagCaps::DRIVER_RUNTIME,
            Self::Api {
                bundle,
                database: Some(db),
                ..
            } if db.read => FlagCaps {
                trust: bundle == "hya/workflow",
                ..FlagCaps::BUNDLES_AND_DB
            },
            Self::Api {
                bundle,
                database: Some(_),
                ..
            } => FlagCaps {
                trust: bundle == "hya/workflow",
                ..FlagCaps::FULL_RUNTIME
            },
            Self::Api { database: None, .. } => FlagCaps::DRIVER_RUNTIME,
        }
    }
}

/// A parsed command line.
#[allow(clippy::large_enum_variant)]
pub(crate) enum Parsed {
    /// A core command (or bare `hya` / `hya -p`).
    Core(Cli),
    /// A bundle-contributed command (at top-level or mounted under a namespace).
    Bundle {
        cli: Cli,
        route: Route,
        args: Value,
        /// Human-readable command label, e.g. `hya goal` or `hya session summarize`.
        label: String,
    },
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct FlagScan {
    config: Option<std::path::PathBuf>,
    profile: Option<String>,
    bare: bool,
    bundles: Option<String>,
    pure: bool,
    ambiguous: bool,
}

fn is_global_flag_token(token: &OsString) -> bool {
    token.to_str().is_some_and(|text| {
        text == "--config"
            || text.starts_with("--config=")
            || text == "--profile"
            || text.starts_with("--profile=")
            || text == "--bare"
            || text == "--pure"
            || text == "--bundles"
            || text.starts_with("--bundles=")
    })
}

fn takes_required_value(arg: &Arg) -> bool {
    arg.get_action().takes_values()
        && arg
            .get_num_args()
            .is_none_or(|range| range.min_values() >= 1)
}

fn find_long_arg<'a>(stack: &[&'a ClapCommand], name: &str) -> Option<&'a Arg> {
    for (idx, cmd) in stack.iter().enumerate().rev() {
        let is_active = idx + 1 == stack.len();
        for arg in cmd.get_arguments() {
            if !is_active && !arg.is_global_set() {
                continue;
            }
            if arg.get_long() == Some(name)
                || arg
                    .get_all_aliases()
                    .into_iter()
                    .flatten()
                    .any(|alias| alias == name)
            {
                return Some(arg);
            }
        }
    }
    None
}

fn find_short_arg<'a>(stack: &[&'a ClapCommand], ch: char) -> Option<&'a Arg> {
    for (idx, cmd) in stack.iter().enumerate().rev() {
        let is_active = idx + 1 == stack.len();
        for arg in cmd.get_arguments() {
            if !is_active && !arg.is_global_set() {
                continue;
            }
            if arg.get_short() == Some(ch)
                || arg
                    .get_all_short_aliases()
                    .into_iter()
                    .flatten()
                    .any(|alias| alias == ch)
            {
                return Some(arg);
            }
        }
    }
    None
}

/// Scan `argv` for genuine `--bare` / `--bundles` / `--pure` flags,
/// stopping at `--` and never misreading values of preceding value-taking flags.
fn scan_global_flags(argv: &[OsString], root: &ClapCommand) -> FlagScan {
    let mut scan = FlagScan::default();
    let mut active: Vec<&ClapCommand> = vec![root];
    let mut i = 1;
    while i < argv.len() {
        let Some(token) = argv[i].to_str() else {
            i += 1;
            continue;
        };
        if token == "--" {
            break;
        }
        if token == "--config" {
            scan.config = argv.get(i + 1).map(std::path::PathBuf::from);
            i += 2;
            continue;
        }
        if let Some(path) = token.strip_prefix("--config=") {
            scan.config = Some(path.into());
            i += 1;
            continue;
        }
        if token == "--profile" {
            scan.profile = argv
                .get(i + 1)
                .and_then(|value| value.to_str())
                .map(str::to_owned);
            i += 2;
            continue;
        }
        if let Some(name) = token.strip_prefix("--profile=") {
            scan.profile = Some(name.to_owned());
            i += 1;
            continue;
        }
        if token == "--bare" {
            scan.bare = true;
            i += 1;
            continue;
        }
        if token == "--pure" {
            scan.pure = true;
            i += 1;
            continue;
        }
        if let Some(spec) = token.strip_prefix("--bundles=") {
            scan.bundles = Some(spec.to_string());
            i += 1;
            continue;
        }
        if token == "--bundles" {
            if let Some(value) = argv.get(i + 1).and_then(|value| value.to_str()) {
                scan.bundles = Some(value.to_string());
                i += 2;
            } else {
                i += 1;
            }
            continue;
        }
        if let Some(rest) = token.strip_prefix("--") {
            if rest.contains('=') {
                i += 1;
                continue;
            }
            if let Some(arg) = find_long_arg(&active, rest) {
                if takes_required_value(arg) {
                    i += 2;
                } else {
                    i += 1;
                }
            } else {
                scan.ambiguous = true;
                let next_is_global = argv.get(i + 1).is_some_and(is_global_flag_token);
                i += if next_is_global { 2 } else { 1 };
            }
            continue;
        }
        if token.starts_with('-') && token.len() > 1 {
            let mut chars = token[1..].chars().peekable();
            let mut advance = 1;
            while let Some(ch) = chars.next() {
                if let Some(arg) = find_short_arg(&active, ch) {
                    if takes_required_value(arg) {
                        if chars.peek().is_none() {
                            advance = 2;
                        }
                        break;
                    }
                } else {
                    scan.ambiguous = true;
                    if chars.peek().is_none() && argv.get(i + 1).is_some_and(is_global_flag_token) {
                        advance = 2;
                    }
                    break;
                }
            }
            i += advance;
            continue;
        }
        if let Some(current) = active.last().copied()
            && let Some(sub) = current.get_subcommands().find(|sub| {
                sub.get_name() == token || sub.get_all_aliases().any(|alias| alias == token)
            })
        {
            active.push(sub);
        }
        i += 1;
    }
    scan
}

/// Build the full `hya` `clap::Command` tree including all active bundle
/// contributions (used by `hya completions` and help rendering).
pub(crate) async fn build_full_command(
    bare: bool,
    bundles: Option<&str>,
    pure: bool,
) -> anyhow::Result<ClapCommand> {
    let contributions = crate::app::cli_contributions_for(bare, bundles, pure)
        .await
        .context("load bundle CLI contributions")?;
    let (command, _) = build_command(&contributions)?;
    Ok(command)
}

/// Parse the core CLI and apply its config overrides before starting Tokio.
pub(crate) fn parse_core(argv: &[OsString]) -> anyhow::Result<Result<Cli, FlagScan>> {
    match Cli::try_parse_from(argv) {
        Ok(cli) => {
            if let Some(path) = &cli.config {
                crate::app::config::set_cli_config_path(std::path::absolute(path)?);
            }
            if let Some(profile) = &cli.profile {
                // Clap also populates the field from the environment. Leave that
                // source to the config loader unless the flag was present.
                let scan = scan_global_flags(argv, &Cli::command());
                if scan.profile.is_some() {
                    crate::app::config::set_cli_profile(profile.clone());
                }
            }
            Ok(Ok(cli))
        }
        Err(error) if error.kind() == clap::error::ErrorKind::DisplayVersion => error.exit(),
        Err(error) => {
            let initial = scan_global_flags(argv, &Cli::command());
            if initial.bare {
                // Build the core tree so the scan recognizes clap's built-in help flags.
                let mut root = Cli::command();
                root.build();
                let core = scan_global_flags(argv, &root);
                if core.bare && !core.ambiguous {
                    error.exit();
                }
            }
            Ok(Err(initial))
        }
    }
}

/// Resolve installed bundle contributions for help and non-core commands.
pub(crate) async fn parse_bundled(
    argv: Vec<OsString>,
    initial: FlagScan,
) -> anyhow::Result<Parsed> {
    if let Some(path) = &initial.config {
        crate::app::config::set_cli_config_path(std::path::absolute(path)?);
    }
    if let Some(profile) = &initial.profile {
        crate::app::config::set_cli_profile(profile.clone());
    }
    let contributions = if initial.ambiguous {
        let candidate = crate::app::cli_contributions_for(false, None, initial.pure)
            .await
            .context("load bundle CLI contributions")?;
        let refined = match build_command(&candidate) {
            Ok((full, _)) => scan_global_flags(&argv, &full),
            Err(_) => initial.clone(),
        };
        match &refined.config {
            Some(path) => crate::app::config::set_cli_config_path(std::path::absolute(path)?),
            None => crate::app::config::clear_cli_config_path(),
        }
        match &refined.profile {
            Some(profile) => crate::app::config::set_cli_profile(profile.clone()),
            None => crate::app::config::clear_cli_profile(),
        }
        if refined.config != initial.config
            || refined.profile != initial.profile
            || refined.bare
            || refined.bundles.is_some()
            || (refined.pure && !initial.pure)
        {
            crate::app::cli_contributions_for(
                refined.bare,
                refined.bundles.as_deref(),
                refined.pure,
            )
            .await
            .context("load bundle CLI contributions")?
        } else {
            candidate
        }
    } else {
        crate::app::cli_contributions_for(initial.bare, initial.bundles.as_deref(), initial.pure)
            .await
            .context("load bundle CLI contributions")?
    };
    parse_with(argv, &contributions).map_err(|error| match error.downcast::<clap::Error>() {
        Ok(clap) => clap.exit(),
        Err(error) => error,
    })
}

/// One mounted bundle contribution in the command tree.
type MountedMap<'a> = BTreeMap<Vec<String>, &'a CliContribution>;

fn format_bundle_about(bundle: &str, about: &str) -> String {
    let trimmed = about.trim();
    if trimmed.is_empty() {
        format!("[from: {bundle}]")
    } else {
        format!("[from: {bundle}] {trimmed}")
    }
}

/// Defense-in-depth check that no argument on `command` (or its nested
/// subcommands) shadows a reserved `hya` flag or attaches args to a namespace.
fn validate_bundle_args_no_shadowing(
    bundle: &str,
    path: &[String],
    command: &CliCommand,
) -> anyhow::Result<()> {
    let full = format!("hya {}", path.join(" "));
    if !command.subcommands.is_empty() && !command.args.is_empty() {
        anyhow::bail!(
            "bundle `{bundle}` namespace command `{full}` cannot declare `args` (would mask subcommand flags)"
        );
    }
    for arg in &command.args {
        for long in arg.long.iter().chain(&arg.aliases) {
            if is_reserved_long_flag(long) {
                anyhow::bail!(
                    "bundle `{bundle}` command `{full}` declares `--{long}`, which shadows a reserved hya flag"
                );
            }
        }
        if let Some(short) = arg.short
            && is_reserved_short_flag(short)
        {
            anyhow::bail!(
                "bundle `{bundle}` command `{full}` declares `-{short}`, which shadows a reserved hya flag"
            );
        }
    }
    for sub in &command.subcommands {
        let mut next = path.to_vec();
        next.push(sub.name.clone());
        validate_bundle_args_no_shadowing(bundle, &next, sub)?;
    }
    Ok(())
}

/// Mount `sub` at `parent` inside `current`, enforcing:
/// - Every parent segment exists;
/// - Non-root parent is a pure namespace (`has_subcommands() == true`), never a leaf action command;
/// - Target name is not `"help"` and does not collide with any core or bundle command/alias at `parent`.
fn mount_at<'a>(
    current: &mut ClapCommand,
    parent_trail: &[String],
    remaining_parent: &[String],
    bundle: &str,
    name: &str,
    sub: ClapCommand,
    mounted: &MountedMap<'a>,
) -> anyhow::Result<()> {
    if let Some((head, tail)) = remaining_parent.split_first() {
        let Some(next) = current
            .get_subcommands()
            .find(|cmd| cmd.get_name() == head.as_str())
            .map(|cmd| cmd.get_name().to_string())
        else {
            let parent_label = if parent_trail.is_empty() {
                head.clone()
            } else {
                format!("{} {head}", parent_trail.join(" "))
            };
            anyhow::bail!(
                "bundle `{bundle}` cannot mount under `hya {parent_label}`: parent command does not exist"
            );
        };
        let mut next_trail = parent_trail.to_vec();
        next_trail.push(next.clone());
        let mut child_err: Option<anyhow::Error> = None;
        let updated = std::mem::take(current).mut_subcommand(next, |mut child| {
            if tail.is_empty() && !child.has_subcommands() {
                child_err = Some(anyhow::anyhow!(
                    "bundle `{bundle}` cannot mount `hya {} {name}` under leaf command `hya {}` (only namespace commands accept subcommands)",
                    next_trail.join(" "),
                    next_trail.join(" ")
                ));
                return child;
            }
            if let Err(err) = mount_at(&mut child, &next_trail, tail, bundle, name, sub.clone(), mounted) {
                child_err = Some(err);
            }
            child
        });
        *current = updated;
        if let Some(err) = child_err {
            return Err(err);
        }
        return Ok(());
    }

    let mut full_path = parent_trail.to_vec();
    full_path.push(name.to_string());
    let display_path = format!("hya {}", full_path.join(" "));

    if name == "help" {
        anyhow::bail!("bundle `{bundle}` cannot shadow reserved command `{display_path}`");
    }
    let collides = current.get_subcommands().any(|existing| {
        existing.get_name() == name || existing.get_all_aliases().any(|alias| alias == name)
    });
    if collides {
        if let Some(other) = mounted.get(&full_path) {
            anyhow::bail!(
                "bundles `{}` and `{bundle}` both contribute `{display_path}`; disable one of them",
                other.bundle
            );
        }
        anyhow::bail!("bundle `{bundle}` cannot shadow core command `{display_path}`");
    }

    *current = std::mem::take(current).subcommand(sub);
    Ok(())
}

fn build_command<'a>(
    contributions: &'a [CliContribution],
) -> anyhow::Result<(ClapCommand, MountedMap<'a>)> {
    let mut command = Cli::command();
    let mut ordered: Vec<&CliContribution> = contributions.iter().collect();
    ordered.sort_by_key(|c| c.command.parent.len());

    let mut mounted: MountedMap<'a> = BTreeMap::new();
    for contribution in ordered {
        let mut full_path = contribution.command.parent.clone();
        full_path.push(contribution.command.name.clone());

        validate_bundle_args_no_shadowing(&contribution.bundle, &full_path, &contribution.command)?;

        let clap_sub = clap_command(&contribution.bundle, &contribution.command);
        mount_at(
            &mut command,
            &[],
            &contribution.command.parent,
            &contribution.bundle,
            &contribution.command.name,
            clap_sub,
            &mounted,
        )?;
        mounted.insert(full_path, contribution);
    }
    Ok((command, mounted))
}

fn parse_with(argv: Vec<OsString>, contributions: &[CliContribution]) -> anyhow::Result<Parsed> {
    let (command, mounted) = build_command(contributions)?;
    let mut matches = command.try_get_matches_from(argv)?;

    // Walk matched subcommands to see if any prefix hits a mounted bundle contribution.
    let matched_bundle = find_matched_bundle(&matches, &mounted);
    if let Some((mount_path, contribution)) = matched_bundle {
        let (_, leaf_matches) =
            walk_to_path(&matches, &mount_path).context("resolve matched bundle subcommand")?;
        let label_prefix = mount_path.join(" ");
        let (route, args, leaf_suffix) = resolve(
            &contribution.bundle,
            &label_prefix,
            &contribution.command,
            leaf_matches,
        )?;
        let full_label = if leaf_suffix.is_empty() {
            format!("hya {label_prefix}")
        } else {
            format!("hya {label_prefix} {leaf_suffix}")
        };
        // Strip the subcommand branch before deserializing root `Cli` flags
        // (global flags are already propagated onto root `matches`).
        let _ = matches.remove_subcommand();
        let cli = Cli::from_arg_matches(&matches)?;
        return Ok(Parsed::Bundle {
            cli,
            route,
            args,
            label: full_label,
        });
    }

    let cli = Cli::from_arg_matches(&matches)?;
    Ok(Parsed::Core(cli))
}

fn find_matched_bundle<'a>(
    root: &ArgMatches,
    mounted: &MountedMap<'a>,
) -> Option<(Vec<String>, &'a CliContribution)> {
    let mut path = Vec::new();
    let mut current = root;
    let mut deepest: Option<(Vec<String>, &'a CliContribution)> = None;
    while let Some((name, sub)) = current.subcommand() {
        path.push(name.to_string());
        if let Some(contribution) = mounted.get(&path) {
            deepest = Some((path.clone(), *contribution));
        }
        current = sub;
    }
    deepest
}

fn walk_to_path<'a>(root: &'a ArgMatches, path: &[String]) -> Option<(&'a str, &'a ArgMatches)> {
    let mut current = root;
    let mut last_name = "";
    for segment in path {
        let (name, sub) = current.subcommand()?;
        if name != segment {
            return None;
        }
        last_name = name;
        current = sub;
    }
    Some((last_name, current))
}

/// Follow subcommands down to the leaf and collect its arguments.
fn resolve(
    bundle: &str,
    top: &str,
    command: &CliCommand,
    matches: &ArgMatches,
) -> anyhow::Result<(Route, Value, String)> {
    if let Some((name, sub)) = matches.subcommand()
        && let Some(child) = command.subcommands.iter().find(|child| child.name == name)
    {
        let (route, args, tail) = resolve(bundle, top, child, sub)?;
        let suffix = if tail.is_empty() {
            name.to_string()
        } else {
            format!("{name} {tail}")
        };
        return Ok((route, args, suffix));
    }
    Ok((
        route_of(bundle, top, command)?,
        collect_args(&command.args, matches),
        String::new(),
    ))
}

fn route_of(bundle: &str, top: &str, command: &CliCommand) -> anyhow::Result<Route> {
    match (&command.driver, &command.api) {
        (Some(driver), None) => Ok(Route::Driver(format!("{bundle}:{driver}"))),
        (None, Some(api)) => Ok(Route::Api {
            bundle: bundle.to_string(),
            api: api.clone(),
            database: (command.database != CliDatabase::None).then(|| Database {
                command: top.to_string(),
                read: command.database == CliDatabase::Read,
                session_arg: command
                    .args
                    .iter()
                    .find(|arg| arg.value == CliValue::Session)
                    .map(|arg| arg.id.clone()),
                refuse: command.routed_refuse.clone(),
            }),
        }),
        _ => anyhow::bail!("bundle `{bundle}` declares a cli command without one route"),
    }
}

fn clap_command(bundle: &str, command: &CliCommand) -> ClapCommand {
    let mut clap =
        ClapCommand::new(command.name.clone()).about(format_bundle_about(bundle, &command.about));
    for arg in &command.args {
        clap = clap.arg(clap_arg(arg));
    }
    for sub in &command.subcommands {
        clap = clap.subcommand(clap_command(bundle, sub));
    }
    if !command.subcommands.is_empty() {
        clap = clap.subcommand_required(true).arg_required_else_help(true);
    }
    clap
}

fn clap_arg(arg: &CliArg) -> Arg {
    let mut clap = Arg::new(arg.id.clone()).help(arg.help.clone());
    if let Some(long) = &arg.long {
        clap = clap.long(long.clone());
    }
    if let Some(short) = arg.short {
        clap = clap.short(short);
    }
    if !arg.aliases.is_empty() {
        clap = clap.aliases(arg.aliases.clone());
    }
    clap = clap.value_name(
        arg.value_name
            .clone()
            .unwrap_or_else(|| arg.id.to_uppercase()),
    );
    if let Some(default) = &arg.default {
        clap = clap.default_value(default.clone());
    }
    if !arg.conflicts_with.is_empty() {
        clap = clap.conflicts_with_all(arg.conflicts_with.clone());
    }
    clap = match arg.value {
        CliValue::Flag => clap.action(ArgAction::SetTrue),
        CliValue::List => clap.action(ArgAction::Append),
        CliValue::Integer => clap.value_parser(clap::value_parser!(u32)),
        CliValue::String | CliValue::Session => clap,
    };
    clap.required(arg.required)
}

fn collect_args(args: &[CliArg], matches: &ArgMatches) -> Value {
    let mut out = Map::new();
    for arg in args {
        let value = match arg.value {
            CliValue::Flag => Value::Bool(matches.get_flag(&arg.id)),
            CliValue::Integer => matches
                .get_one::<u32>(&arg.id)
                .map_or(Value::Null, |value| Value::from(*value)),
            CliValue::String | CliValue::Session => matches
                .get_one::<String>(&arg.id)
                .map_or(Value::Null, |value| Value::String(value.clone())),
            CliValue::List => Value::Array(
                matches
                    .get_many::<String>(&arg.id)
                    .into_iter()
                    .flatten()
                    .map(|value| Value::String(value.clone()))
                    .collect(),
            ),
        };
        out.insert(arg.id.clone(), value);
    }
    Value::Object(out)
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;

    fn contributions_for(bundle: &str, yaml: &str) -> Vec<CliContribution> {
        let commands: Vec<CliCommand> = serde_norway::from_str(yaml).unwrap();
        commands
            .into_iter()
            .map(|command| CliContribution {
                bundle: bundle.into(),
                command,
            })
            .collect()
    }

    fn contributions(yaml: &str) -> Vec<CliContribution> {
        contributions_for("acme/demo", yaml)
    }

    fn argv(line: &str) -> Vec<OsString> {
        line.split_whitespace().map(OsString::from).collect()
    }

    const DEMO: &str = r#"
- name: echo
  about: Repeat a line
  driver: echo
  args:
    - { id: text, long: text, required: true }
    - { id: times, long: times, value: integer, default: "1" }
    - { id: loud, long: loud, value: flag }
    - { id: tag, long: tag, value: list }
- name: group
  about: Custom group
  subcommands:
    - { name: list, about: List items, api: list, args: [{ id: name }] }
"#;

    #[test]
    fn bundle_commands_parse_and_render_from_bundle_help_badge() {
        let contribs = contributions(DEMO);
        let (mut cmd, _) = build_command(&contribs).unwrap();
        let root_help = cmd.render_long_help().to_string();
        assert!(
            root_help.contains("[from: acme/demo] Repeat a line"),
            "{root_help}"
        );
        assert!(
            root_help.contains("[from: acme/demo] Custom group"),
            "{root_help}"
        );

        let echo_help = cmd
            .find_subcommand_mut("echo")
            .unwrap()
            .render_long_help()
            .to_string();
        assert!(
            echo_help.starts_with("[from: acme/demo] Repeat a line"),
            "{echo_help}"
        );

        let Parsed::Bundle {
            route, args, label, ..
        } = parse_with(argv("hya echo --text hi --tag a --tag b --loud"), &contribs).unwrap()
        else {
            panic!("expected a bundle command");
        };
        assert_eq!(label, "hya echo");
        assert_eq!(route, Route::Driver("acme/demo:echo".into()));
        assert_eq!(
            args,
            serde_json::json!({ "text": "hi", "times": 1, "loud": true, "tag": ["a", "b"] })
        );

        let Parsed::Bundle {
            route, args, label, ..
        } = parse_with(argv("hya group list docs"), &contribs).unwrap()
        else {
            panic!("expected a nested bundle command");
        };
        assert_eq!(label, "hya group list");
        assert_eq!(
            route,
            Route::Api {
                bundle: "acme/demo".into(),
                api: "list".into(),
                database: None,
            }
        );
        assert_eq!(args, serde_json::json!({ "name": "docs" }));
    }

    #[test]
    fn arbitrary_position_mounting_under_core_and_bundle_namespaces() {
        let mut contribs = contributions_for(
            "acme/session-ext",
            r#"
- name: summarize
  parent: [session]
  about: Summarize a session
  api: summarize
  database: true
  args:
    - { id: session, long: session, value: session, required: true }
- name: extra
  parent: [group]
  about: Extend another bundle namespace
  driver: extra
  args:
    - { id: target, required: true }
"#,
        );
        contribs.extend(contributions(DEMO));

        let (mut cmd, _) = build_command(&contribs).unwrap();
        let session_help = cmd
            .find_subcommand_mut("session")
            .unwrap()
            .render_long_help()
            .to_string();
        assert!(
            session_help.contains("[from: acme/session-ext] Summarize a session"),
            "{session_help}"
        );

        // Trailing shared flag `--db` is preserved when nested under a core namespace!
        let Parsed::Bundle {
            cli,
            route,
            args,
            label,
        } = parse_with(
            argv("hya session summarize --session hysec_1 --db /tmp/s.db"),
            &contribs,
        )
        .unwrap()
        else {
            panic!("expected nested bundle command under core namespace");
        };
        assert_eq!(label, "hya session summarize");
        assert_eq!(cli.db.as_deref(), Some("/tmp/s.db"));
        assert_eq!(args["session"], "hysec_1");
        assert!(matches!(
            route,
            Route::Api {
                ref bundle,
                ref api,
                database: Some(_),
            } if bundle == "acme/session-ext" && api == "summarize"
        ));

        // Extending another bundle's namespace works regardless of registration order!
        let Parsed::Bundle {
            route, args, label, ..
        } = parse_with(argv("hya group extra docs"), &contribs).unwrap()
        else {
            panic!("expected bundle-under-bundle command");
        };
        assert_eq!(label, "hya group extra");
        assert_eq!(route, Route::Driver("acme/session-ext:extra".into()));
        assert_eq!(args["target"], "docs");
    }

    #[test]
    fn rejects_shadowing_leaf_mounting_and_reserved_flags() {
        // Cannot shadow core top-level command
        let shadow_root = contributions("- { name: server, driver: x }");
        assert!(build_command(&shadow_root).is_err());

        // Cannot shadow core nested subcommand
        let shadow_nested = contributions("- { name: list, parent: [session], driver: x }");
        assert!(build_command(&shadow_nested).is_err());

        // Cannot shadow `help`
        let shadow_help = contributions("- { name: help, parent: [session], driver: x }");
        assert!(build_command(&shadow_help).is_err());

        // Cannot mount under a leaf action command (violates anti-masking rule)
        let mount_on_leaf = contributions("- { name: sub, parent: [exec], driver: x }");
        let err = build_command(&mount_on_leaf).unwrap_err().to_string();
        assert!(err.contains("leaf command"), "{err}");

        // Cannot mount under a nested leaf command (`session list`)
        let mount_on_nested_leaf =
            contributions("- { name: sub, parent: [session, list], driver: x }");
        assert!(build_command(&mount_on_nested_leaf).is_err());

        // Cannot mount under nonexistent parent
        let missing_parent = contributions("- { name: sub, parent: [nope], driver: x }");
        assert!(build_command(&missing_parent).is_err());

        // Cannot declare reserved flag even on pre-prepared CliCommand
        let shadow_flag =
            contributions("- { name: ok, driver: x, args: [{ id: model, long: model }] }");
        assert!(build_command(&shadow_flag).is_err());

        // Two bundles cannot collide at the same mounted path
        let mut dup = contributions_for("acme/a", "- { name: ping, parent: [session], driver: a }");
        dup.extend(contributions_for(
            "acme/b",
            "- { name: ping, parent: [session], driver: b }",
        ));
        assert!(build_command(&dup).is_err());
    }

    fn fixture_commands(ids: &[&str]) -> Vec<CliContribution> {
        const GOAL_CLI: &str = r#"
- name: goal
  about: >-
    Headless goal mode: iterate the agent until an independent evaluator
    reports the goal met, or the iteration cap trips.
  driver: goal
  args:
    - id: prompt
      required: true
      value_name: GOAL
      help: Goal description to pursue and verify.
    - id: max_iterations
      long: max-iterations
      value: integer
      default: "6"
      help: Iteration cap for goal mode.
    - id: evaluator_model
      long: evaluator-model
      value_name: PROVIDER/MODEL
      help: Evaluator model for goal mode as `provider/model`.
"#;
        const LOOP_CLI: &str = r#"
- name: loop
  about: >-
    Loop mode: iterate the agent toward `<TARGET>` until the deterministic
    `--while`/`--until` condition, a `hya/loop:should_stop` hook, or the
    independent verifier stops the run.
  driver: loop
  args:
    - id: target
      required: true
      value_name: TARGET
      help: 'The loop target: what "done" means, judged independently.'
    - id: max_iterations
      long: max-iterations
      value: integer
      help: Iteration budget (clamped to 1..=100 by the loop's hard ceiling).
    - id: while
      long: while
      value_name: CMD
      conflicts_with: [until]
      help: Keep looping while this shell command exits 0.
    - id: until
      long: until
      value_name: CMD
      help: Stop when this shell command exits 0.
    - id: evaluator_model
      long: evaluator-model
      value_name: PROVIDER/MODEL
      help: Verifier/planner model as `provider/model`.
"#;
        ids.iter()
            .flat_map(|id| {
                let yaml = match *id {
                    "hya/goal" => GOAL_CLI,
                    "hya/loop" => LOOP_CLI,
                    "hya/workflow" => include_str!("../tests/fixtures/workflow-cli.yaml"),
                    _ => panic!("no fixture for {id}"),
                };
                contributions(yaml).into_iter().map(|mut contribution| {
                    contribution.bundle = (*id).to_string();
                    contribution
                })
            })
            .collect()
    }

    #[test]
    fn goal_and_loop_are_explicit_bundle_commands_with_positional_targets() {
        let contributions = fixture_commands(&["hya/goal", "hya/loop"]);
        let Parsed::Bundle {
            route, args, label, ..
        } = parse_with(
            argv("hya goal ship --max-iterations 3 --evaluator-model deep/o3-mini"),
            &contributions,
        )
        .unwrap()
        else {
            panic!("expected goal command");
        };
        assert_eq!(label, "hya goal");
        assert_eq!(route, Route::Driver("hya/goal:goal".into()));
        assert_eq!(
            args,
            serde_json::json!({ "prompt": "ship", "max_iterations": 3, "evaluator_model": "deep/o3-mini" })
        );

        let Parsed::Bundle {
            route, args, label, ..
        } = parse_with(
            argv("hya loop green --max-iterations 5 --while true --evaluator-model deep/o3-mini"),
            &contributions,
        )
        .unwrap()
        else {
            panic!("expected loop command");
        };
        assert_eq!(label, "hya loop");
        assert_eq!(route, Route::Driver("hya/loop:loop".into()));
        assert_eq!(
            args,
            serde_json::json!({
                "target": "green",
                "max_iterations": 5,
                "while": "true",
                "until": null,
                "evaluator_model": "deep/o3-mini",
            })
        );

        // `-p` is always core single-turn shortcut, never hijacked by `hya/goal`.
        assert!(matches!(
            parse_with(argv("hya -p ship"), &contributions).unwrap(),
            Parsed::Core(ref cli) if cli.print.as_deref() == Some("ship")
        ));

        for rejected in [
            "hya loop green --while a --until b",
            "hya loop --budget 2 green",
            "hya -p ship --max-iterations 3",
        ] {
            assert!(
                parse_with(argv(rejected), &contributions).is_err(),
                "{rejected}"
            );
        }
    }

    #[test]
    fn scan_global_flags_ignores_flag_values_and_post_double_dash_tokens() {
        let contributions = fixture_commands(&["hya/goal", "hya/loop", "hya/workflow"]);
        let (full, _) = build_command(&contributions).unwrap();

        // Flag value `--bare` for `-p` is NOT global `--bare`.
        assert_eq!(
            scan_global_flags(&argv("hya -p --bare"), &full),
            FlagScan {
                config: None,
                profile: None,
                bare: false,
                bundles: None,
                pure: false,
                ambiguous: false,
            }
        );
        // Arguments after `--` are never read as `--bare` / `--bundles` / `--pure`.
        assert_eq!(
            scan_global_flags(
                &argv("hya loop ok -- --bare --bundles workflow --pure"),
                &full,
            ),
            FlagScan {
                config: None,
                profile: None,
                bare: false,
                bundles: None,
                pure: false,
                ambiguous: false,
            }
        );
        // Genuine global flags before or after boolean bundle flags ARE detected.
        assert_eq!(
            scan_global_flags(&argv("hya --bare --pure -p hi"), &Cli::command()),
            FlagScan {
                config: None,
                profile: None,
                bare: true,
                bundles: None,
                pure: true,
                ambiguous: false,
            }
        );
        assert_eq!(
            scan_global_flags(&argv("hya --bundles workflow,tui workflow list"), &full),
            FlagScan {
                config: None,
                profile: None,
                bare: false,
                bundles: Some("workflow,tui".to_string()),
                pure: false,
                ambiguous: false,
            }
        );
        assert_eq!(
            scan_global_flags(&argv("hya workflow list --json --bundles=workflow"), &full),
            FlagScan {
                config: None,
                profile: None,
                bare: false,
                bundles: Some("workflow".to_string()),
                pure: false,
                ambiguous: false,
            }
        );
        assert_eq!(
            scan_global_flags(&argv("hya workflow list --json --bare"), &full),
            FlagScan {
                config: None,
                profile: None,
                bare: true,
                bundles: None,
                pure: false,
                ambiguous: false,
            }
        );
    }
}
