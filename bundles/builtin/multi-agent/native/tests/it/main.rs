//! Integration tests of `hya/multi-agent` in the real app composition, built
//! as one binary. The bundle and `hya/agent-channels` load from the cdylibs
//! of the same Cargo invocation: name `-p hya-multi-agent -p
//! hya-agent-channels -p hya-workflow-bundle` together.

mod support;

mod contract;
mod replay;

mod nested_spawn_tree;
mod public_delete;
mod resident_lifecycle;
mod spawn_admission;
