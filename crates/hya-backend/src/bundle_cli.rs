//! `hya` commands contributed by enabled bundles (`cli:` in `bundle.yaml`,
//! ADR-0040): built into the command line at startup and routed to the
//! bundle's driver or BundleApi endpoint (on `--db` with `database: true` or
//! `read`).

use std::ffi::OsString;

use anyhow::Context as _;
use clap::{
    Arg, ArgAction, ArgMatches, Command as ClapCommand, CommandFactory, FromArgMatches, Parser as _,
};
use hya_app::CliContribution;
use hya_bundle::{
    CliArg, CliCommand, CliCommandKind, CliDatabase, CliGlobalFlag, CliRoutedRefusal, CliValue,
};
use serde_json::{Map, Value};

use crate::cli_args::Cli;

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
    /// Top-level command name, for messages (`hya <command>: …`).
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
}

/// A parsed command line.
pub(crate) enum Parsed {
    /// A core command (or bare `hya`).
    Core(Cli),
    /// `hya -p <PROMPT>`: through the prompt driver when an enabled bundle
    /// claims `-p`, else one headless turn.
    Prompt {
        cli: Cli,
        route: Option<Route>,
        args: Value,
    },
    /// A bundle-contributed command.
    Bundle { cli: Cli, route: Route, args: Value },
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct FlagScan {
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

/// Scan `argv` for genuine global `--bare` / `--bundles` / `--pure` flags,
/// stopping at `--` and never misreading values of preceding value-taking flags
/// (such as `--target --bare`, `--target --bundles`, or `-p --bare`).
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

/// Parse `argv`. The core command line is tried first; bundle contributions
/// are loaded only when it does not parse, when help is asked, or for `-p`.
pub(crate) async fn parse(argv: Vec<OsString>) -> anyhow::Result<Parsed> {
    match Cli::try_parse_from(&argv) {
        Ok(cli) if cli.prompt.is_none() => {
            if let Some(path) = &cli.config {
                hya_app::config::set_cli_config_path(std::path::absolute(path)?);
            }
            if let Some(profile) = &cli.profile {
                // Clap also populates the field from the environment. Leave that
                // source to the config loader unless the flag was present.
                let scan = scan_global_flags(&argv, &Cli::command());
                if scan.profile.is_some() {
                    hya_app::config::set_cli_profile(profile.clone());
                }
            }
            Ok(Parsed::Core(cli))
        }
        Err(error) if error.kind() == clap::error::ErrorKind::DisplayVersion => error.exit(),
        _ => {
            let initial = scan_global_flags(&argv, &Cli::command());
            if let Some(path) = &initial.config {
                hya_app::config::set_cli_config_path(std::path::absolute(path)?);
            }
            if let Some(profile) = &initial.profile {
                hya_app::config::set_cli_profile(profile.clone());
            }
            let contributions = if initial.ambiguous {
                // Unknown flags preceded `--bare`, `--bundles`, or `--pure`;
                // resolve against the full CLI schema (still respecting
                // `initial.pure` so `--pure` never opens the installed bundle
                // registry).
                let candidate = hya_app::cli_contributions_for(false, None, initial.pure)
                    .await
                    .context("load bundle CLI contributions")?;
                let refined = match build_command(&candidate) {
                    Ok((full, _, _)) => scan_global_flags(&argv, &full),
                    Err(_) => initial.clone(),
                };
                if let Some(path) = &refined.config {
                    hya_app::config::set_cli_config_path(std::path::absolute(path)?);
                }
                if refined.config != initial.config
                    || refined.bare
                    || refined.bundles.is_some()
                    || (refined.pure && !initial.pure)
                {
                    hya_app::cli_contributions_for(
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
                hya_app::cli_contributions_for(
                    initial.bare,
                    initial.bundles.as_deref(),
                    initial.pure,
                )
                .await
                .context("load bundle CLI contributions")?
            };
            parse_with(argv, &contributions).map_err(|error| {
                match error.downcast::<clap::Error>() {
                    Ok(clap) => clap.exit(),
                    Err(error) => error,
                }
            })
        }
    }
}

fn build_command(
    contributions: &[CliContribution],
) -> anyhow::Result<(ClapCommand, Option<&CliContribution>, Vec<&CliContribution>)> {
    let mut command = Cli::command();
    let core_names: Vec<String> = command
        .get_subcommands()
        .map(|sub| sub.get_name().to_string())
        .collect();
    let mut prompt: Option<&CliContribution> = None;
    let mut commands: Vec<&CliContribution> = Vec::new();
    for contribution in contributions {
        match contribution.command.kind {
            CliCommandKind::Prompt => {
                if let Some(first) = prompt {
                    anyhow::bail!(
                        "bundles `{}` and `{}` both claim `hya -p`; disable one of them",
                        first.bundle,
                        contribution.bundle
                    );
                }
                prompt = Some(contribution);
                for arg in &contribution.command.args {
                    command = command.arg(clap_arg(arg).requires("prompt"));
                }
            }
            CliCommandKind::Command => {
                let name = contribution.command.name.as_deref().unwrap_or_default();
                if core_names.iter().any(|core| core == name) {
                    anyhow::bail!(
                        "bundle `{}` contributes `hya {name}`, which is a core command",
                        contribution.bundle
                    );
                }
                if let Some(other) = commands
                    .iter()
                    .find(|other| other.command.name == contribution.command.name)
                {
                    anyhow::bail!(
                        "bundles `{}` and `{}` both contribute `hya {name}`; disable one of them",
                        other.bundle,
                        contribution.bundle
                    );
                }
                commands.push(contribution);
                command = command.subcommand(clap_command(&contribution.command));
            }
        }
    }
    Ok((command, prompt, commands))
}

fn parse_with(argv: Vec<OsString>, contributions: &[CliContribution]) -> anyhow::Result<Parsed> {
    let (command, prompt, commands) = build_command(contributions)?;
    let mut matches = command.try_get_matches_from(argv)?;
    let bundle_command = matches.subcommand_name().and_then(|name| {
        commands
            .iter()
            .find(|c| c.command.name.as_deref() == Some(name))
    });
    if let Some(contribution) = bundle_command
        && let Some((_, sub)) = matches.remove_subcommand()
    {
        let cli = Cli::from_arg_matches(&matches)?;
        let command = &contribution.command;
        let name = command.name.as_deref().unwrap_or_default();
        let (route, args) = resolve(&contribution.bundle, name, command, &sub)?;
        return Ok(Parsed::Bundle { cli, route, args });
    }
    finish_core(matches, prompt)
}

fn finish_core(matches: ArgMatches, prompt: Option<&CliContribution>) -> anyhow::Result<Parsed> {
    let cli = Cli::from_arg_matches(&matches)?;
    if cli.prompt.is_none() {
        return Ok(Parsed::Core(cli));
    }
    let (route, args) = match prompt {
        Some(contribution) => {
            let mut args = collect_args(&contribution.command.args, &matches);
            if let Value::Object(map) = &mut args {
                map.insert(
                    "prompt".into(),
                    Value::String(cli.prompt.clone().unwrap_or_default()),
                );
            }
            (
                Some(route_of(&contribution.bundle, "-p", &contribution.command)?),
                args,
            )
        }
        None => (None, Value::Null),
    };
    Ok(Parsed::Prompt { cli, route, args })
}

/// Follow subcommands down to the leaf and collect its arguments; `top` is
/// the top-level command name.
fn resolve(
    bundle: &str,
    top: &str,
    command: &CliCommand,
    matches: &ArgMatches,
) -> anyhow::Result<(Route, Value)> {
    if let Some((name, sub)) = matches.subcommand()
        && let Some(child) = command
            .subcommands
            .iter()
            .find(|child| child.name.as_deref() == Some(name))
    {
        return resolve(bundle, top, child, sub);
    }
    Ok((
        route_of(bundle, top, command)?,
        collect_args(&command.args, matches),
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

fn clap_command(command: &CliCommand) -> ClapCommand {
    let mut clap =
        ClapCommand::new(command.name.clone().unwrap_or_default()).about(command.about.clone());
    for arg in &command.args {
        clap = clap.arg(clap_arg(arg));
    }
    for sub in &command.subcommands {
        clap = clap.subcommand(clap_command(sub));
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

    fn contributions(yaml: &str) -> Vec<CliContribution> {
        let commands: Vec<CliCommand> = serde_norway::from_str(yaml).unwrap();
        commands
            .into_iter()
            .map(|command| CliContribution {
                bundle: "acme/demo".into(),
                command,
            })
            .collect()
    }

    fn argv(line: &str) -> Vec<OsString> {
        line.split_whitespace().map(OsString::from).collect()
    }

    const DEMO: &str = r#"
- name: echo
  driver: echo
  args:
    - { id: text, long: text, required: true }
    - { id: times, long: times, value: integer, default: "1" }
    - { id: loud, long: loud, value: flag }
    - { id: tag, long: tag, value: list }
- kind: prompt
  driver: goal
  args:
    - { id: rounds, long: rounds, value: integer, default: "6" }
- name: group
  subcommands:
    - { name: list, api: list, args: [{ id: name }] }
"#;

    #[test]
    fn bundle_commands_parse_into_their_route_and_arguments() {
        let parsed = parse_with(
            argv("hya echo --text hi --tag a --tag b --loud"),
            &contributions(DEMO),
        )
        .unwrap();
        let Parsed::Bundle { route, args, .. } = parsed else {
            panic!("expected a bundle command");
        };
        assert_eq!(route, Route::Driver("acme/demo:echo".into()));
        assert_eq!(
            args,
            serde_json::json!({ "text": "hi", "times": 1, "loud": true, "tag": ["a", "b"] })
        );

        let Parsed::Bundle { route, args, .. } =
            parse_with(argv("hya group list docs"), &contributions(DEMO)).unwrap()
        else {
            panic!("expected a nested bundle command");
        };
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
    fn database_routes_carry_the_command_name_session_and_refusals() {
        let contributions = contributions(
            r#"
- name: flow
  subcommands:
    - name: run
      api: run
      database: true
      args:
        - { id: name }
        - { id: session, long: session, value: session }
        - { id: revision, long: revision }
        - { id: input, long: input, value: list }
      routed_refuse:
        - { arg: revision, reason: "revision" }
        - { arg: input, reason: "input" }
        - { flag: yolo, reason: "yolo" }
    - { name: list, api: list, database: read }
"#,
        );
        let parse = |line: &str| {
            let Parsed::Bundle { cli, route, args } =
                parse_with(argv(line), &contributions).unwrap()
            else {
                panic!("expected a bundle command");
            };
            let Route::Api {
                database: Some(database),
                ..
            } = route
            else {
                panic!("expected a database route");
            };
            (cli, database, args)
        };
        assert!(parse("hya flow list").1.read);
        let (cli, database, args) = parse("hya flow run demo --session ses_1");
        assert_eq!(database.command, "flow");
        assert!(!database.read);
        assert_eq!(database.session(&args), Some("ses_1"));
        assert_eq!(database.refusal(&args, &cli), None);
        for (line, reason) in [
            ("hya flow run --revision r --input a=b", "revision"),
            ("hya flow run --input a=b --yolo", "input"),
            ("hya --yolo flow run", "yolo"),
        ] {
            let (cli, database, args) = parse(line);
            assert_eq!(database.session(&args), None, "{line}");
            assert_eq!(database.refusal(&args, &cli), Some(reason), "{line}");
        }
    }

    #[test]
    fn prompt_claim_adds_top_level_flags_and_core_commands_still_parse() {
        let Parsed::Prompt { route, args, .. } =
            parse_with(argv("hya -p ship --rounds 3"), &contributions(DEMO)).unwrap()
        else {
            panic!("expected a prompt run");
        };
        assert_eq!(route, Some(Route::Driver("acme/demo:goal".into())));
        assert_eq!(args, serde_json::json!({ "prompt": "ship", "rounds": 3 }));

        let Parsed::Prompt { route, .. } = parse_with(argv("hya -p ship"), &[]).unwrap() else {
            panic!("expected a prompt run");
        };
        assert_eq!(route, None);

        assert!(matches!(
            parse_with(argv("hya models"), &contributions(DEMO)).unwrap(),
            Parsed::Core(_)
        ));
    }

    fn first_party(ids: &[&str]) -> Vec<CliContribution> {
        hya_bundle_tooling::install_source_preparer();
        ids.iter()
            .flat_map(|id| {
                let catalog = hya_bundle::first_party_bundle(id).unwrap();
                catalog.bundles()[0]
                    .cli()
                    .iter()
                    .map(|command| CliContribution {
                        bundle: (*id).to_string(),
                        command: command.clone(),
                    })
                    .collect::<Vec<_>>()
            })
            .collect()
    }

    /// `hya -p` and `hya loop` keep their pre-bundle flag surface.
    #[test]
    fn goal_and_loop_flags_are_byte_compatible() {
        let contributions = first_party(&["hya/goal", "hya/loop"]);
        let Parsed::Prompt { route, args, .. } = parse_with(
            argv("hya -p ship --max-iterations 3 --evaluator-model deep/o3-mini"),
            &contributions,
        )
        .unwrap() else {
            panic!("expected goal mode");
        };
        assert_eq!(route, Some(Route::Driver("hya/goal:goal".into())));
        assert_eq!(
            args,
            serde_json::json!({ "prompt": "ship", "max_iterations": 3, "evaluator_model": "deep/o3-mini" })
        );
        let Parsed::Prompt { args, .. } = parse_with(argv("hya -p ship"), &contributions).unwrap()
        else {
            panic!("expected goal mode");
        };
        assert_eq!(args["max_iterations"], 6);

        let Parsed::Bundle { route, args, .. } = parse_with(
            argv("hya loop --target green --budget 5 --while true --evaluator-model deep/o3-mini"),
            &contributions,
        )
        .unwrap() else {
            panic!("expected loop mode");
        };
        assert_eq!(route, Route::Driver("hya/loop:loop".into()));
        assert_eq!(
            args,
            serde_json::json!({
                "target": "green", "budget": 5, "max_iterations": null, "while": "true",
                "until": null, "evaluator_model": "deep/o3-mini",
            })
        );
        let Parsed::Bundle { args, .. } = parse_with(
            argv("hya loop --target docs --until false --max-iterations 3"),
            &contributions,
        )
        .unwrap() else {
            panic!("expected loop mode");
        };
        assert_eq!(
            (&args["max_iterations"], &args["until"]),
            (&serde_json::json!(3), &serde_json::json!("false"))
        );

        for rejected in [
            "hya loop --target x --while a --until b",
            "hya loop --budget 2",
        ] {
            assert!(
                parse_with(argv(rejected), &contributions).is_err(),
                "{rejected}"
            );
        }
    }

    #[test]
    fn a_bundle_cannot_shadow_a_core_command() {
        let shadow = contributions("- { name: serve, driver: x }");
        assert!(parse_with(argv("hya serve"), &shadow).is_err());
    }

    #[test]
    fn prompt_contributed_flags_require_prompt_and_validate_u32_bounds() {
        let contributions = first_party(&["hya/goal", "hya/loop"]);
        // Bare `hya`, core subcommands, and other bundle commands still parse
        // cleanly even though `--max-iterations` has a default and requires `-p`.
        assert!(matches!(
            parse_with(argv("hya"), &contributions).unwrap(),
            Parsed::Core(_)
        ));
        assert!(matches!(
            parse_with(argv("hya models"), &contributions).unwrap(),
            Parsed::Core(_)
        ));
        assert!(matches!(
            parse_with(argv("hya loop --target x"), &contributions).unwrap(),
            Parsed::Bundle { .. }
        ));

        // Passing `-p`-contributed flags without `-p` fails at clap parse time.
        for rejected in [
            "hya --max-iterations 3",
            "hya --evaluator-model deep/o3-mini",
            "hya --max-iterations 3 models",
        ] {
            let err = parse_with(argv(rejected), &contributions).err().unwrap();
            let clap_err = err.downcast::<clap::Error>().unwrap();
            assert_eq!(
                clap_err.kind(),
                clap::error::ErrorKind::MissingRequiredArgument,
                "{rejected}: {clap_err}"
            );
        }

        // `u32` overflow fails at clap parse time with exit code 2.
        for overflow in [
            "hya loop --target x --max-iterations 5000000000",
            "hya loop --target x --budget 5000000000",
            "hya -p ship --max-iterations 5000000000",
        ] {
            let err = parse_with(argv(overflow), &contributions).err().unwrap();
            let clap_err = err.downcast::<clap::Error>().unwrap();
            assert_eq!(
                clap_err.kind(),
                clap::error::ErrorKind::ValueValidation,
                "{overflow}: {clap_err}"
            );
        }
    }

    #[test]
    fn scan_global_flags_ignores_flag_values_and_post_double_dash_tokens() {
        let contributions = first_party(&["hya/goal", "hya/loop", "hya/workflow"]);
        let (full, _, _) = build_command(&contributions).unwrap();

        // Flag value `--bare` for `--target` or `-p` is NOT global `--bare`.
        assert_eq!(
            scan_global_flags(&argv("hya loop --target --bare"), &full),
            FlagScan {
                config: None,
                profile: None,
                bare: false,
                bundles: None,
                pure: false,
                ambiguous: false,
            }
        );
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
        assert_eq!(
            scan_global_flags(&argv("hya loop --target --bundles"), &full),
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
                &argv("hya loop --target ok -- --bare --bundles workflow --pure"),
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
        assert_eq!(
            scan_global_flags(&argv("hya --connect --bare"), &Cli::command()),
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
