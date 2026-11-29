//! Integration tests of `hya/multi-agent` in the real app composition, built
//! as one binary. The bundle and `hya/agent-channels` load from the cdylibs
//! of the same Cargo invocation: name every bundle package (`-p
//! hya-multi-agent -p hya-agent-channels -p hya-workflow ...`) together.

mod support;

mod contract;
mod governor;
mod headless_run;
mod replay;
mod spawn_point;
mod task_tool;
mod visibility;

mod nested_spawn_tree;
mod public_delete;
mod resident_lifecycle;
mod spawn_admission;

mod mail_routing;
mod members_api;
mod report_and_wait;
mod server_members;
mod team_mail;
mod turn_end;
