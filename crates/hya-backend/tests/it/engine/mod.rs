//! Integration tests for `hya-engine`, built as one binary; each module covers one domain.

mod support;

mod catalog_and_agents;
mod hooks_and_scope;
mod kernel;
mod perf_fanout;
mod permissions_and_tools;
mod reasoning_deadline_guard;
mod retry_fallback;
mod revert_and_usage;
mod shell_and_attachments;
mod stream_backpressure;
mod turn_end_and_recovery;
mod turn_loop;
