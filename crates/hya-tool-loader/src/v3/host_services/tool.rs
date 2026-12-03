use super::*;
use crate::v3::tool::{Reservation, ToolScope};
use hya_tool::{
    Action, NestedAgentRunRequest, PostWritePlane, ProjectScope, QuestionAnswer, QuestionInfo,
    QuestionKind, QuestionOption, QuestionPrompt, Resource, SkillCatalogOrigin, ToolError,
};

impl ToolScope {
    fn active(&self) -> Result<tokio_util::task::task_tracker::TaskTrackerToken> {
        // Count admission before testing expiry so terminal drain sees every
        // reverse call that can still access the tool context.
        let task = self.reverse_calls.token();
        self.check_active()?;
        Ok(task)
    }

    fn check_active(&self) -> Result<()> {
        if self.expired.is_cancelled() || self.ctx.cancel.is_cancelled() {
            return Err(STATUS_CANCELLED.into());
        }
        Ok(())
    }

    async fn interruptible<T>(
        &self,
        call: &Incoming,
        future: impl Future<Output = T>,
    ) -> Result<T> {
        tokio::select! {
            biased;
            () = self.expired.cancelled() => Err(STATUS_CANCELLED.into()),
            () = self.ctx.cancel.cancelled() => Err(STATUS_CANCELLED.into()),
            () = call.cancelled() => Err(STATUS_CANCELLED.into()),
            result = future => Ok(result),
        }
    }

    async fn nested<M, O>(
        &self,
        request: &mut Request<M>,
        input: w::ToolInvocation,
        reply: &mut Request<O>,
    ) -> Result<w::ToolResult> {
        if !self
            .ctx
            .nested
            .list()
            .iter()
            .any(|schema| schema.name.as_str() == input.tool)
        {
            return Err(error(
                STATUS_PERMISSION_DENIED,
                "nested tool is outside the calling view",
            ));
        }
        let output = self
            .ctx
            .nested
            .call(&input.tool, body(request, &input.arguments)?)
            .await;
        Ok(w::ToolResult {
            outcome: Some(match output {
                Ok(value) => w::tool_result::Outcome::Output(json(reply, &value)?),
                Err(err) => {
                    let code = match err {
                        ToolError::Cancelled => STATUS_CANCELLED,
                        ToolError::Input(_) => STATUS_INVALID_ARGUMENT,
                        ToolError::Permission(_) => STATUS_PERMISSION_DENIED,
                        ToolError::Overloaded(_) => STATUS_RESOURCE_EXHAUSTED,
                        _ => STATUS_INTERNAL,
                    };
                    w::tool_result::Outcome::Error(w::OperationError {
                        code,
                        message: err.to_string(),
                        detail: None,
                    })
                }
            }),
            ..Default::default()
        })
    }
}

impl tool_host::Handler<Incoming, Attachment> for Services {
    async fn apply_effects(
        &self,
        call: &Incoming,
        mut request: Request<h::ApplyEffectsRequest>,
    ) -> Response<h::ApplyEffectsResponse> {
        let scope = call.tool_scope()?;
        let _active = scope.active()?;
        let mut reply = Request::<h::ApplyEffectsResponse>::default();
        for effect in std::mem::take(&mut request.message.effects) {
            scope.check_active()?;
            let result = apply(call, &scope, &mut request, &mut reply, effect.effect).await;
            let outcome = result.unwrap_or_else(|err| {
                h::effect_completion::Outcome::Error(w::OperationError {
                    code: err.code,
                    message: err.message,
                    detail: None,
                })
            });
            reply.message.completions.push(h::EffectCompletion {
                effect_id: effect.effect_id,
                outcome: Some(outcome),
            });
        }
        Ok(reply)
    }

    async fn list_nested(
        &self,
        call: &Incoming,
        request: Request<h::ListNestedRequest>,
    ) -> Response<h::ListNestedResponse> {
        let scope = call.tool_scope()?;
        let _active = scope.active()?;
        let schemas = scope.ctx.nested.list();
        let (offset, max, key) =
            cursor(request.message.page.as_ref(), &call.options.context_token)?;
        let mut reply = Request::<h::ListNestedResponse>::default();
        for schema in schemas.iter().skip(offset).take(max) {
            let input = json(&mut reply, &schema.input_schema)?;
            let output = schema
                .output_schema
                .as_ref()
                .map(|value| json(&mut reply, value))
                .transpose()?;
            reply.message.tools.push(w::ToolSchema {
                name: schema.name.to_string(),
                description: schema.description.clone(),
                input_schema: Some(input),
                output_schema: output,
            });
        }
        reply.message.next_cursor = next_cursor(
            key,
            offset.saturating_add(reply.message.tools.len()),
            schemas.len(),
        );
        Ok(reply)
    }

    async fn call_nested(
        &self,
        call: &Incoming,
        mut request: Request<w::ToolInvocation>,
    ) -> Response<w::ToolResult> {
        let scope = call.tool_scope()?;
        let _active = scope.active()?;
        let input = std::mem::take(&mut request.message);
        let mut reply = Packet::default();
        reply.message = scope.nested(&mut request, input, &mut reply).await?;
        Ok(reply)
    }

    async fn workspace_state(
        &self,
        call: &Incoming,
        _: Request<w::Empty>,
    ) -> Response<h::WorkspaceStateResponse> {
        let scope = call.tool_scope()?;
        let _active = scope.active()?;
        let revision = scope
            .ctx
            .nested
            .workspace_state()
            .await
            .map_err(|err| error(STATUS_FAILED_PRECONDITION, err.to_string()))?;
        Ok(Packet::new(h::WorkspaceStateResponse { revision }))
    }

    async fn run_agent(
        &self,
        call: &Incoming,
        request: Request<h::RunAgentRequest>,
    ) -> Response<h::RunAgentResponse> {
        let scope = call.tool_scope()?;
        let _active = scope.active()?;
        let input = request.message;
        let result = scope
            .ctx
            .nested
            .run_agent(NestedAgentRunRequest {
                agent: input.agent,
                prompt: input.prompt,
                description: input.description,
                model: input
                    .model
                    .as_ref()
                    .map(|model| model_ref(model).to_string()),
                effort: input.model.and_then(|model| model.reasoning),
                timeout_secs: input.timeout_secs,
            })
            .await
            .map_err(|err| error(STATUS_FAILED_PRECONDITION, err.to_string()))?;
        let status = match result.status.as_str() {
            "done" => h::AgentRunState::Done,
            "failed" => h::AgentRunState::Failed,
            "cancelled" => h::AgentRunState::Cancelled,
            "timeout" => h::AgentRunState::Timeout,
            _ => return Err(error(STATUS_INTERNAL, "unknown nested run outcome")),
        };
        Ok(Packet::new(h::RunAgentResponse {
            handle: result.handle,
            session: result.session,
            status: status as i32,
            report: result.report,
        }))
    }

    async fn read_skill(
        &self,
        call: &Incoming,
        request: Request<h::ReadSkillRequest>,
    ) -> Response<h::ReadSkillResponse> {
        let scope = call.tool_scope()?;
        let _active = scope.active()?;
        let name = request.message.name;
        scope
            .interruptible(
                call,
                scope
                    .ctx
                    .permission
                    .assert(Action::Skill, Resource::Skill(name.clone())),
            )
            .await?
            .map_err(permission_error)?;
        let skill = scope
            .ctx
            .skills
            .require(&scope.ctx.workdir, &name)
            .map_err(|err| error(STATUS_NOT_FOUND, err.to_string()))?;
        let mut reply = Request::<h::ReadSkillResponse>::default();
        let markdown = Some(text_attachment(&mut reply, skill.content)?);
        reply.message.skill = Some(h::Skill {
            name: skill.name,
            markdown,
            directory: skill.dir.as_deref().map(path_bytes),
            origin: match skill.origin {
                SkillCatalogOrigin::Filesystem => h::SkillOrigin::Filesystem,
                SkillCatalogOrigin::Embedded => h::SkillOrigin::Embedded,
                SkillCatalogOrigin::Virtual => h::SkillOrigin::Virtual,
            } as i32,
            ..Default::default()
        });
        Ok(reply)
    }

    async fn read_context(
        &self,
        call: &Incoming,
        _: Request<w::Empty>,
    ) -> Response<w::bundle::ToolCallContext> {
        let scope = call.tool_scope()?;
        let _active = scope.active()?;
        Ok(Packet::new(scope.metadata.clone()))
    }
    async fn store_artifact(
        &self,
        call: &Incoming,
        request: Request<h::StoreArtifactRequest>,
    ) -> Response<h::StoreArtifactResponse> {
        let scope = call.tool_scope()?;
        let _active = scope.active()?;
        let (media, data) =
            attachment(&request, &required(request.message.body, "artifact body")?)?;
        if !matches!(media, MEDIA_TEXT | MEDIA_JSON) || std::str::from_utf8(data).is_err() {
            return Err(invalid("expected a UTF-8 artifact attachment"));
        }
        if request.message.media_type.is_empty() {
            return Err(invalid("missing artifact media type"));
        }
        let data = data.to_vec();
        let store = scope.ctx.artifacts.store(&scope.ctx.workdir);
        let name = scope.name.clone();
        let media_type = request.message.media_type;
        let meta = tokio::task::spawn_blocking(move || store.store(&name, &media_type, &data))
            .await
            .map_err(|err| error(STATUS_INTERNAL, err.to_string()))?
            .map_err(|err| error(STATUS_INTERNAL, err.to_string()))?;
        Ok(Packet::new(h::StoreArtifactResponse { uri: meta.handle() }))
    }
}

fn text_attachment<M>(packet: &mut Request<M>, value: String) -> Result<w::AttachmentRef> {
    packet.attach(Attachment::Slab(Slab::new(
        MEDIA_TEXT,
        value.into_bytes().into_boxed_slice(),
    )))
}

fn permission_error(err: hya_tool::PermissionError) -> CallError {
    match err {
        hya_tool::PermissionError::Denied { .. } => {
            error(STATUS_PERMISSION_DENIED, err.to_string())
        }
        hya_tool::PermissionError::Unavailable => error(STATUS_UNAVAILABLE, err.to_string()),
    }
}

async fn apply(
    call: &Incoming,
    scope: &ToolScope,
    request: &mut Request<h::ApplyEffectsRequest>,
    reply: &mut Request<h::ApplyEffectsResponse>,
    effect: Option<h::tool_effect::Effect>,
) -> Result<h::effect_completion::Outcome> {
    use h::{effect_completion::Outcome as O, tool_effect::Effect as E};
    let ctx = &scope.ctx;
    Ok(match required(effect, "tool effect")? {
        E::Permission(input) => {
            let action = Action::custom(required(input.action, "permission action")?.name);
            let resource = decode_permission_resource(input.resource)?;
            let outcome = if input.interactive {
                scope
                    .interruptible(call, ctx.permission.assert(action, resource))
                    .await?
            } else {
                ctx.permission
                    .check_non_interactive(action, &resource, None)
                    .await
            };
            let (decision, feedback) = match outcome {
                Ok(()) => (w::PermissionDecision::AllowOnce, None),
                Err(hya_tool::PermissionError::Denied { feedback, .. }) => {
                    (w::PermissionDecision::Reject, feedback)
                }
                Err(err) => return Err(permission_error(err)),
            };
            O::Permission(w::PermissionOutcome {
                decision: decision as i32,
                feedback,
            })
        }
        E::ReserveFiles(input) => {
            let reserve = scope.reserve.as_ref().ok_or(STATUS_FAILED_PRECONDITION)?;
            if input.paths.is_empty() {
                return Err(invalid("reservation requires paths"));
            }
            let mut reservation = Reservation {
                paths: Vec::new(),
                guards: Vec::new(),
            };
            let workspace = ProjectScope::for_ctx(ctx);
            for requested in input.paths {
                let path = ctx.workdir.join(path(requested));
                let canonical = hya_tool::project_scope::resolve_path(&path).map_err(|_| {
                    invalid(format!("unresolvable reservation path {}", path.display()))
                })?;
                let guard = reserve(&canonical).ok_or_else(|| {
                    error(
                        STATUS_PERMISSION_DENIED,
                        "path is outside the tool's write reservation",
                    )
                })?;
                scope
                    .interruptible(
                        call,
                        workspace.authorize(&ctx.permission, &canonical, |workspace| {
                            workspace.outside_dir_pattern(&canonical)
                        }),
                    )
                    .await?
                    .map_err(permission_error)?;
                scope
                    .interruptible(
                        call,
                        ctx.permission.assert(
                            Action::Edit,
                            Resource::Path(canonical.to_string_lossy().into_owned()),
                        ),
                    )
                    .await?
                    .map_err(permission_error)?;
                reservation.paths.push(canonical);
                reservation.guards.push(guard);
            }
            let mut reservations = scope.effects.lock().await;
            scope.check_active()?;
            reservations.next += 1;
            let token = reservations.next;
            let paths = reservation
                .paths
                .iter()
                .map(|path| path_bytes(path))
                .collect();
            reservations.held.insert(token, reservation);
            O::Reservation(h::FileReservation { token, paths })
        }
        E::ReleaseReservation(token) => {
            let mut reservations = scope.effects.lock().await;
            scope.check_active()?;
            reservations.held.remove(&token).ok_or(STATUS_NOT_FOUND)?;
            O::Released(w::Empty {})
        }
        E::PostWrite(input) => {
            let requested = ctx.workdir.join(path(input.path));
            let canonical = tokio::fs::canonicalize(&requested)
                .await
                .map_err(|err| error(STATUS_NOT_FOUND, err.to_string()))?;
            let reservations = scope.effects.lock().await;
            scope.check_active()?;
            let reservation = reservations
                .held
                .get(&input.reservation_token)
                .ok_or(STATUS_FAILED_PRECONDITION)?;
            if !reservation.paths.contains(&canonical) {
                return Err(error(
                    STATUS_PERMISSION_DENIED,
                    "path is outside this reservation",
                ));
            }
            if !tokio::fs::metadata(&canonical)
                .await
                .is_ok_and(|metadata| metadata.is_file())
            {
                return Err(invalid("post-write requires a regular file"));
            }
            let plane = ctx
                .extension::<PostWritePlane>()
                .ok_or(STATUS_UNAVAILABLE)?;
            let outcome = plane.normalize(&ctx.workdir, &canonical).await;
            O::PostWrite(h::PostWriteOutcome {
                modified: outcome.modified,
                warnings: outcome.warnings,
            })
        }
        E::CallNested(input) => O::Nested(scope.nested(request, input, reply).await?),
        E::Ask(input) => {
            let questions = input
                .questions
                .into_iter()
                .map(|question| {
                    let kind = if question.options.is_empty() {
                        QuestionKind::FreeText {
                            default: question.default_text,
                        }
                    } else {
                        QuestionKind::Select {
                            options: question.options.iter().map(|o| o.label.clone()).collect(),
                            allow_custom: question.allow_custom.unwrap_or(false),
                        }
                    };
                    QuestionPrompt::new(
                        QuestionInfo {
                            question: question.question,
                            header: question.header,
                            multiple: question.multiple,
                            custom: question.allow_custom,
                            options: question
                                .options
                                .into_iter()
                                .map(|o| QuestionOption {
                                    label: o.label,
                                    description: o.description,
                                })
                                .collect(),
                        },
                        kind,
                    )
                })
                .collect();
            let answers = scope
                .interruptible(call, ctx.interaction.ask_many(questions))
                .await?
                .map_err(|err| error(STATUS_UNAVAILABLE, err.to_string()))?;
            use h::question_answer::Answer;
            O::Answers(h::Answers {
                answers: answers
                    .into_iter()
                    .map(|answer| h::QuestionAnswer {
                        answer: Some(match answer {
                            QuestionAnswer::Selected(index) => {
                                Answer::Selected(h::SelectedOptions {
                                    indices: vec![index as u32],
                                })
                            }
                            QuestionAnswer::SelectedMany(indices) => {
                                Answer::Selected(h::SelectedOptions {
                                    indices: indices.into_iter().map(|idx| idx as u32).collect(),
                                })
                            }
                            QuestionAnswer::FreeText(text) => Answer::FreeText(text),
                            QuestionAnswer::Cancelled => Answer::Cancelled(w::Empty {}),
                        }),
                    })
                    .collect(),
            })
        }
        E::ReadUri(uri) => {
            scope
                .interruptible(
                    call,
                    ctx.permission
                        .assert(Action::Read, Resource::Path(uri.clone())),
                )
                .await?
                .map_err(permission_error)?;
            let content = ctx
                .handles()
                .resolve_uri(ctx.session, &uri)
                .await
                .map_err(|err| error(STATUS_NOT_FOUND, err.to_string()))?;
            O::UriContent(h::UriContent {
                body: Some(text_attachment(reply, content.body)?),
                media_type: content.media_type,
                metadata: content
                    .metadata
                    .as_ref()
                    .map(|value| json(reply, value))
                    .transpose()?,
            })
        }
        E::WriteUri(input) => {
            let (media, data) = attachment(request, &required(input.content, "URI content")?)?;
            if media != MEDIA_TEXT {
                return Err(invalid("expected a UTF-8 text attachment"));
            }
            let content = std::str::from_utf8(data)
                .map_err(|err| invalid(err.to_string()))?
                .to_owned();
            scope
                .interruptible(
                    call,
                    ctx.permission
                        .assert(Action::Edit, Resource::Path(input.uri.clone())),
                )
                .await?
                .map_err(permission_error)?;
            let outcome = ctx
                .handles()
                .write_uri(ctx.session, &input.uri, &content)
                .await
                .map_err(|err| error(STATUS_FAILED_PRECONDITION, err.to_string()))?;
            let value = match outcome {
                hya_tool::handle::WriteHandleOutcome::Handled(value) => value,
                hya_tool::handle::WriteHandleOutcome::LocalPath(path) => {
                    let workspace = ProjectScope::for_ctx(ctx);
                    scope
                        .interruptible(
                            call,
                            workspace.authorize(&ctx.permission, &path, |workspace| {
                                workspace.outside_dir_pattern(&path)
                            }),
                        )
                        .await?
                        .map_err(permission_error)?;
                    scope
                        .interruptible(
                            call,
                            ctx.permission.assert(
                                Action::Edit,
                                Resource::Path(path.to_string_lossy().into_owned()),
                            ),
                        )
                        .await?
                        .map_err(permission_error)?;
                    let parent = path
                        .parent()
                        .ok_or_else(|| invalid("missing parent directory for local URI"))?;
                    tokio::fs::create_dir_all(parent)
                        .await
                        .map_err(|err| error(STATUS_INTERNAL, err.to_string()))?;
                    tokio::fs::write(path, &content)
                        .await
                        .map_err(|err| error(STATUS_INTERNAL, err.to_string()))?;
                    serde_json::json!({"ok": true, "bytes": content.len()})
                }
            };
            O::UriResult(json(reply, &value)?)
        }
    })
}
