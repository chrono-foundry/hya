use crate::app::config::{active_config_path, list_profiles, show_profile};
use clap::Subcommand;

#[derive(Subcommand)]
pub(crate) enum ProfileCommand {
    /// List standalone profiles beside the active config file.
    List,
    /// Show metadata, inheritance, and merged overrides.
    Show {
        /// Profile name.
        name: String,
    },
}

pub(crate) fn run(command: ProfileCommand) -> anyhow::Result<()> {
    let config_file = active_config_path();
    match command {
        ProfileCommand::List => {
            for profile in list_profiles(&config_file)? {
                if let Some(description) = profile.description {
                    println!("{}\t{description}", profile.name);
                } else {
                    println!("{}", profile.name);
                }
            }
        }
        ProfileCommand::Show { name } => {
            let profile = show_profile(&config_file, &name)?;
            println!("# {}", profile.summary.path.display());
            println!("# Inheritance: {}", profile.chain.join(" -> "));
            if let Some(description) = profile.summary.description {
                for line in description.lines() {
                    println!("# {line}");
                }
            }
            let mut effective = serde_json::to_value(&profile.effective)?;
            crate::config_cmd::redact_config_json(&mut effective);
            println!("{}", serde_json::to_string_pretty(&effective)?);
        }
    }
    Ok(())
}
