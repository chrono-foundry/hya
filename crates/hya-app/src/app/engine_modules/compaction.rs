//! An automatic check sends only model and pressure metadata. One fold
//! exchanges a snapshot and up to two summary results on a single stream.
use super::{
    Error, ExternalCompaction, Items, STATUS_INTERNAL, failure, json, send,
    wire::compaction::{
        DecideRequest, DecideResponse, decide_request as decide, plan_request as req,
        plan_request_tag as tag, plan_response as reply, plan_response_tag as out,
    },
};
use futures::future::BoxFuture;
use hya_domain::domain::{
    Role, context::ReasoningReplayPolicy, context_tokens::TokenAccountingMode,
};
use hya_engine::modules::{
    Compaction, CompactionDecision, CompactionInput, CompactionWindow, FoldAccess, FoldContent,
    FoldDecision, FoldExchange, FoldInput, FoldPartKind, FoldResult, FoldSummary, FoldTrigger,
    ModuleBinding, ModuleError,
};
use prost::Message;
use serde_json::Value;
use std::borrow::Cow;
use tokio::time::Instant;

fn window(w: CompactionWindow) -> decide::Window {
    let accounting = match w.accounting {
        TokenAccountingMode::Auto => decide::Accounting::Auto,
        TokenAccountingMode::Provider => decide::Accounting::Provider,
        TokenAccountingMode::Estimate => decide::Accounting::Estimate,
    };
    let replay = match w.reasoning_replay {
        ReasoningReplayPolicy::None => decide::Replay::None,
        ReasoningReplayPolicy::ProviderData => decide::Replay::ProviderData,
        ReasoningReplayPolicy::SignedCurrentTurn => decide::Replay::SignedCurrentTurn,
        ReasoningReplayPolicy::ReasoningContent => decide::Replay::ReasoningContent,
        ReasoningReplayPolicy::GoogleThought => decide::Replay::GoogleThought,
    };
    decide::Window {
        effective_tokens: w.effective_tokens,
        physical_tokens: w.physical_tokens,
        accounting: accounting.into(),
        usage_reporting: w.usage_reporting,
        reasoning_replay: replay.into(),
        sends_tool_images: w.sends_tool_images,
    }
}

impl Compaction for ExternalCompaction {
    fn binding(&self) -> Option<&ModuleBinding> {
        Some(&self.policy.binding)
    }

    fn check_live(&self) -> Result<(), ModuleError> {
        self.plan.check_live().map_err(failure)
    }

    fn decide<'a>(
        &'a self,
        input: &'a CompactionInput<'_>,
    ) -> BoxFuture<'a, Result<CompactionDecision, ModuleError>> {
        Box::pin(async move {
            let request = DecideRequest {
                model: input.model.as_str().into(),
                window: Some(window(input.window)),
                used: input.used,
                overhead_tokens: input.overhead_tokens as u64,
                options_json: self.options.clone(),
            };
            let response: DecideResponse = self.policy.call(request, None).await?;
            Ok(CompactionDecision {
                compact_above: response.compact_above.ok_or(ModuleError::InvalidDecision)?,
                checkpoint_at: response.checkpoint_at,
            })
        })
    }

    fn open_plan(&self, deadline: Instant) -> Result<Box<dyn FoldExchange + '_>, ModuleError> {
        Ok(Box::new(Exchange {
            module: self,
            deadline,
            stream: None,
        }))
    }
}

struct Exchange<'a> {
    module: &'a ExternalCompaction,
    deadline: Instant,
    stream: Option<Items<'a>>,
}

impl FoldExchange for Exchange<'_> {
    fn plan<'a>(
        &'a mut self,
        input: &'a FoldInput<'_>,
    ) -> BoxFuture<'a, Result<FoldDecision, ModuleError>> {
        Box::pin(async move { self.next(input).await.map_err(failure) })
    }

    fn interrupted(&mut self) -> BoxFuture<'_, ModuleError> {
        Box::pin(async move {
            match &mut self.stream {
                Some(io) => failure(io.interrupted().await),
                None => ModuleError::InvalidDecision,
            }
        })
    }
}

impl Exchange<'_> {
    async fn next(&mut self, input: &FoldInput<'_>) -> Result<FoldDecision, Error> {
        let mut io = if let Some(attempt) = input.attempts.last() {
            let mut io = self.stream.take().ok_or(Error::BadReply)?;
            io.resume_upload()?;
            send(
                &mut io,
                tag::ATTEMPT,
                req::Attempt {
                    cut_ref: attempt.cut_ref,
                    has_text: attempt.text.is_some(),
                },
            )
            .await?;
            if let Some(text) = &attempt.text {
                io.bytes(tag::SUMMARY_TEXT, text.as_bytes()).await?;
            }
            io
        } else {
            let policy = &self.module.policy;
            let records = self
                .module
                .plan
                .open(
                    policy.root,
                    &policy.binding.revoked,
                    self.deadline,
                    policy.binding.max_output_bytes,
                )
                .await?;
            let mut io = Items::new(records);
            snapshot(&mut io, input, &self.module.options).await?;
            io
        };
        io.flush().await?;
        let (tag, body) = io.read().await?;
        let decision = match tag {
            out::NEED_SUMMARY => {
                let r = reply::NeedSummary::decode(body).map_err(|_| Error::BadReply)?;
                io.resume_upload()?;
                self.stream = Some(io);
                return Ok(FoldDecision::NeedSummary {
                    cut_ref: r.cut_ref,
                    system: r.system,
                    user: r.user,
                });
            }
            out::NO_CHANGE if body.is_empty() => FoldDecision::NoChange,
            out::FOLD => {
                let r = reply::Fold::decode(body).map_err(|_| Error::BadReply)?;
                use reply::Summary;
                let summary = match (r.summary(), r.extract) {
                    (Summary::None, None) => FoldSummary::None,
                    (Summary::Previous, None) => FoldSummary::Previous,
                    (Summary::Generated, None) => FoldSummary::Generated,
                    (Summary::Extract, Some(text)) => FoldSummary::Extract(text),
                    _ => return Err(Error::BadReply),
                };
                FoldDecision::Fold {
                    cut_ref: r.cut_ref,
                    content: FoldContent {
                        summary,
                        user_refs: r.user_refs,
                        file_refs: r.file_refs,
                    },
                }
            }
            out::FAILED if body.is_empty() => {
                io.finish().await?;
                return Err(Error::Provider(STATUS_INTERNAL));
            }
            _ => return Err(Error::BadReply),
        };
        io.finish().await?;
        Ok(decision)
    }
}

async fn snapshot(io: &mut Items<'_>, input: &FoldInput<'_>, options: &[u8]) -> Result<(), Error> {
    let trigger = match input.trigger {
        FoldTrigger::Manual => req::Trigger::Manual,
        FoldTrigger::Automatic => req::Trigger::Automatic,
        FoldTrigger::Model => req::Trigger::Model,
    };
    send(
        io,
        tag::BEGIN,
        req::Begin {
            trigger: trigger.into(),
            model: input.model.as_str().into(),
            window: input.window.map(window),
            pressure: input.pressure.map(|p| req::Pressure {
                used: p.used,
                threshold: p.threshold,
            }),
            overhead_tokens: input.overhead_tokens as u64,
            current_ref: input.current_ref,
            todo_offered: input.todo_offered,
            options_json: options.to_vec(),
        },
    )
    .await?;
    for row in input.history {
        let role = match row.role {
            Role::User => req::Role::User,
            Role::Assistant => req::Role::Assistant,
            Role::System => req::Role::System,
        };
        send(
            io,
            tag::ROW,
            req::Row {
                message_ref: row.message_ref,
                role: role.into(),
            },
        )
        .await?;
        for part in row.parts() {
            send(
                io,
                tag::PART,
                req::Part {
                    part_ref: part.part_ref,
                    step: part.step as u64,
                },
            )
            .await?;
            match part.kind {
                FoldPartKind::Text(text) => io.bytes(tag::TEXT, text.as_bytes()).await?,
                FoldPartKind::Tool {
                    name,
                    input,
                    result,
                } => {
                    use req::Result as State;
                    let (state, output) = match result {
                        FoldResult::Pending => (State::Pending, None),
                        FoldResult::Running => (State::Running, None),
                        FoldResult::Completed(Value::String(text)) => {
                            (State::OutputText, Some(Cow::Borrowed(text.as_bytes())))
                        }
                        FoldResult::Completed(value) => {
                            (State::OutputJson, Some(Cow::Owned(json(value)?)))
                        }
                        FoldResult::Evicted(text) => {
                            (State::Evicted, Some(Cow::Borrowed(text.as_bytes())))
                        }
                        FoldResult::Error(text) => {
                            (State::Error, Some(Cow::Borrowed(text.as_bytes())))
                        }
                    };
                    send(
                        io,
                        tag::TOOL,
                        req::Tool {
                            name: name.into(),
                            result: state.into(),
                        },
                    )
                    .await?;
                    io.bytes(tag::INPUT_JSON, &json(input)?).await?;
                    if let Some(body) = output {
                        io.bytes(tag::OUTPUT, &body).await?;
                    }
                }
            }
        }
    }
    for cut in input.cuts {
        send(
            io,
            tag::CUT,
            req::Cut {
                cut_ref: cut.cut_ref,
                kept_head: cut.kept_head,
                through_part: cut.through_part,
                retained_tokens: cut.retained_tokens,
            },
        )
        .await?;
    }
    if let Some(text) = input.previous_summary {
        io.bytes(tag::PREVIOUS_SUMMARY, text.as_bytes()).await?;
    }
    for todo in input.todos {
        send(
            io,
            tag::TODO,
            req::Todo {
                id: todo.id.clone(),
                content: todo.content.clone(),
                status: todo.status.as_str().into(),
            },
        )
        .await?;
    }
    for file in input.file_facts {
        let access = match file.access {
            FoldAccess::Read => req::Access::Read,
            FoldAccess::Modified => req::Access::Modified,
        };
        send(
            io,
            tag::FILE,
            req::File {
                file_ref: file.file_ref,
                message_ref: file.message_ref,
                part_ref: file.part_ref,
                access: access.into(),
                path: file.path.into(),
            },
        )
        .await?;
    }
    io.bytes(tag::INPUT_END, &[]).await
}
