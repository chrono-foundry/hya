use super::*;
use hya_proto as p;

fn agent(value: &p::bundle::PreparedAgent, fields: &HashSet<&str>) -> h::AgentDescriptor {
    use p::bundle::{AgentRole, HandoffPolicy};
    let all = fields.is_empty();
    let include = |field| all || fields.contains(field);
    h::AgentDescriptor {
        name: value.id.0.clone(),
        description: include("description")
            .then(|| value.description.clone())
            .flatten(),
        model_policy: include("model_policy").then(|| h::AgentModelPolicy {
            model: value.model_policy.model.clone(),
            category: value.model_policy.category.clone(),
            reasoning: value.model_policy.reasoning.clone(),
        }),
        system: include("system").then(|| value.prompt.clone()).flatten(),
        resources: include("resources").then(|| h::ResourceView {
            allow: value.resource_view.allow.clone(),
            deny: value.resource_view.deny.clone(),
            aliases: value.resource_view.aliases.clone().into_iter().collect(),
            namespace: value.resource_view.namespace.clone(),
        }),
        role: if include("role") {
            (match value.role {
                AgentRole::Main => h::AgentRole::Main,
                AgentRole::Child => h::AgentRole::Child,
            }) as i32
        } else {
            0
        },
        color: include("color").then(|| value.color.clone()).flatten(),
        prompt_source: include("prompt_source")
            .then(|| value.prompt_source.clone().map(String::into_bytes))
            .flatten(),
        prompt_digest: include("prompt_digest")
            .then(|| value.prompt_digest.clone())
            .flatten(),
        workdir: include("workdir")
            .then(|| value.workdir.clone().map(String::into_bytes))
            .flatten(),
        can_spawn: if include("can_spawn") {
            value
                .can_spawn
                .iter()
                .map(|agent| agent.0.clone())
                .collect()
        } else {
            Vec::new()
        },
        private: include("private") && value.private,
        advertise: if include("advertise") {
            value.advertise.clone()
        } else {
            Vec::new()
        },
        handoff: if include("handoff") {
            (match value.handoff {
                HandoffPolicy::Model => h::HandoffPolicy::Model,
                HandoffPolicy::Deterministic => h::HandoffPolicy::Deterministic,
            }) as i32
        } else {
            0
        },
        hook_refs: if include("hook_refs") {
            value.hook_refs.clone()
        } else {
            Vec::new()
        },
    }
}

const BUNDLE_FIELDS: &[&str] = &[
    "id",
    "version",
    "enabled",
    "publisher",
    "digest",
    "agents",
    "manifest",
];
const BUNDLE_DEFAULT: &[&str] = &["id", "version", "enabled", "publisher", "digest"];

fn bundle<M>(
    reply: &mut Request<M>,
    value: &p::bundle::Bundle,
    fields: &HashSet<&str>,
) -> Result<h::BundleDescriptor> {
    let identity = value.identity();
    Ok(h::BundleDescriptor {
        id: identity.id.clone(),
        version: if fields.contains("version") {
            identity.version.clone()
        } else {
            String::new()
        },
        publisher: if fields.contains("publisher") {
            identity.publisher.clone()
        } else {
            String::new()
        },
        digest: if fields.contains("digest") {
            value.digest().into()
        } else {
            String::new()
        },
        enabled: fields.contains("enabled"),
        manifest: fields
            .contains("manifest")
            .then(|| json(reply, value))
            .transpose()?,
        agents: if fields.contains("agents") {
            value
                .agents()
                .iter()
                .map(|value| agent(value, &HashSet::new()))
                .collect()
        } else {
            Vec::new()
        },
        ..Default::default()
    })
}

impl catalog_reader::Handler<Incoming, Attachment> for Services {
    async fn get_agent(
        &self,
        _: &Incoming,
        req: Request<h::GetAgentRequest>,
    ) -> Response<h::GetAgentResponse> {
        let h::GetAgentRequest {
            name,
            session,
            field_mask,
        } = req.message;
        let fields = [
            "name",
            "description",
            "system",
            "model_policy",
            "resources",
            "role",
            "color",
            "prompt_source",
            "prompt_digest",
            "workdir",
            "can_spawn",
            "private",
            "advertise",
            "handoff",
            "hook_refs",
        ];
        let selected = mask(field_mask.as_ref(), &fields, &fields)?;
        let result = self
            .host
            .catalog_reader()
            .get_agent(&name.into(), session.as_deref().map(parse).transpose()?)
            .await
            .map_err(host_error)?;
        Ok(Packet::new(h::GetAgentResponse {
            agent: result.as_ref().map(|value| agent(value, &selected)),
        }))
    }

    async fn get_bundle(
        &self,
        _: &Incoming,
        req: Request<h::GetBundleRequest>,
    ) -> Response<h::GetBundleResponse> {
        let fields = mask(
            req.message.field_mask.as_ref(),
            BUNDLE_FIELDS,
            BUNDLE_DEFAULT,
        )?;
        let result = self
            .host
            .catalog_reader()
            .get_bundle(&req.message.id)
            .await
            .map_err(host_error)?;
        let mut reply = Packet::<h::GetBundleResponse, _>::default();
        reply.message.bundle = result
            .as_ref()
            .map(|value| bundle(&mut reply, value, &fields))
            .transpose()?;
        Ok(reply)
    }

    async fn bundle_config(
        &self,
        _: &Incoming,
        req: Request<h::BundleConfigRequest>,
    ) -> Response<h::BundleConfigResponse> {
        let target = if req.message.bundle.is_empty() {
            &self.bundle
        } else {
            &req.message.bundle
        };
        if target != &self.bundle {
            return Err(error(
                STATUS_PERMISSION_DENIED,
                "bundle configuration is private to its owner",
            ));
        }
        let value = self
            .host
            .catalog_reader()
            .bundle_config(target)
            .await
            .map_err(host_error)?;
        let mut reply = Packet::<h::BundleConfigResponse, _>::default();
        reply.message.config = Some(json(
            &mut reply,
            &select_json(value, req.message.field_mask.as_ref())?,
        )?);
        Ok(reply)
    }

    async fn global_config(
        &self,
        _: &Incoming,
        req: Request<h::GlobalConfigRequest>,
    ) -> Response<h::GlobalConfigResponse> {
        let value = self
            .host
            .catalog_reader()
            .global_config()
            .await
            .map_err(host_error)?;
        let mut reply = Packet::<h::GlobalConfigResponse, _>::default();
        reply.message.config = Some(json(
            &mut reply,
            &select_json(value, req.message.field_mask.as_ref())?,
        )?);
        Ok(reply)
    }

    async fn resolve_scope_catalog(
        &self,
        _: &Incoming,
        req: Request<h::ResolveScopeCatalogRequest>,
    ) -> Response<h::ResolveScopeCatalogResponse> {
        let h::ResolveScopeCatalogRequest {
            session,
            directory,
            page,
            field_mask,
        } = req.message;
        let fields = [
            "workdir",
            "project_roots",
            "bundles",
            "runtime_fingerprint",
            "diagnostics",
        ];
        let selected = mask(field_mask.as_ref(), &fields, &fields)?;
        let snapshot = self
            .host
            .catalog_reader()
            .resolve_scope_catalog(
                session.as_deref().map(parse).transpose()?,
                directory.clone().map(path).as_deref(),
            )
            .await
            .map_err(host_error)?;
        let (offset, max, key) = cursor(
            page.as_ref(),
            &(
                &self.bundle,
                session,
                directory,
                &field_mask,
                &snapshot.runtime_fingerprint,
            ),
        )?;
        let mut reply = Packet::new(h::ResolveScopeCatalogResponse {
            workdir: if selected.contains("workdir") {
                path_bytes(&snapshot.workdir)
            } else {
                Vec::new()
            },
            project_roots: if selected.contains("project_roots") {
                snapshot
                    .project_roots
                    .iter()
                    .map(|value| path_bytes(value))
                    .collect()
            } else {
                Vec::new()
            },
            runtime_fingerprint: if selected.contains("runtime_fingerprint") {
                snapshot.runtime_fingerprint
            } else {
                String::new()
            },
            diagnostics: if selected.contains("diagnostics") {
                snapshot.diagnostics
            } else {
                Vec::new()
            },
            bundles: Vec::new(),
            next_cursor: Vec::new(),
        });
        if selected.contains("bundles") {
            let descriptor_fields = BUNDLE_DEFAULT.iter().copied().collect();
            reply.message.next_cursor =
                next_cursor(key, offset.saturating_add(max), snapshot.bundles.len());
            reply.message.bundles = snapshot
                .bundles
                .iter()
                .skip(offset)
                .take(max)
                .map(|value| bundle(&mut reply, value, &descriptor_fields))
                .collect::<Result<_>>()?;
        }
        Ok(reply)
    }

    async fn agent_call_options(
        &self,
        _: &Incoming,
        req: Request<h::AgentCallOptionsRequest>,
    ) -> Response<h::AgentCallOptionsResponse> {
        let h::AgentCallOptionsRequest { session, agent } = req.message;
        let result = self
            .host
            .catalog_reader()
            .agent_call_options(parse(&session)?, &agent.into())
            .await
            .map_err(host_error)?;
        Ok(Packet::new(result.map_or_else(
            h::AgentCallOptionsResponse::default,
            |value| h::AgentCallOptionsResponse {
                system: value.system,
                model: value.model.as_ref().map(model),
                reasoning: value.reasoning,
            },
        )))
    }

    async fn authorize_agent_run(
        &self,
        _: &Incoming,
        req: Request<h::AuthorizeAgentRunRequest>,
    ) -> Response<w::Empty> {
        let h::AuthorizeAgentRunRequest {
            session,
            caller,
            agent,
        } = req.message;
        self.host
            .catalog_reader()
            .authorize_agent_run(parse(&session)?, &caller.into(), &agent.into())
            .await
            .map_err(host_error)?;
        Ok(Packet::default())
    }

    async fn authorize_permission(
        &self,
        _: &Incoming,
        req: Request<h::AuthorizePermissionRequest>,
    ) -> Response<w::Empty> {
        use hya_tool::Resource;
        let h::AuthorizePermissionRequest {
            action,
            resource,
            tool,
            read_only,
        } = req.message;
        let action = required(action, "permission action")?;
        if action.name.trim().is_empty() {
            return Err(invalid("empty permission action"));
        }
        let resource = required(resource, "permission resource")?;
        let identifier = || required(resource.identifier, "resource identifier");
        let resource = match resource.kind.as_str() {
            "tool" => Resource::Tool(identifier()?),
            "path" => Resource::Path(match resource.path {
                Some(value) => String::from_utf8(value).map_err(|err| invalid(err.to_string()))?,
                None => identifier()?,
            }),
            "glob" => Resource::Glob(identifier()?),
            "command" => Resource::Command(identifier()?),
            "agent" => Resource::Agent(identifier()?),
            "url" => Resource::Url(identifier()?),
            "web_search" => Resource::WebSearch(identifier()?),
            "skill" => Resource::Skill(identifier()?),
            "any" => Resource::Any,
            _ => return Err(invalid("unknown permission resource kind")),
        };
        self.host
            .catalog_reader()
            .authorize_permission(
                hya_tool::Action::custom(action.name),
                resource,
                tool.as_deref(),
                read_only,
            )
            .await
            .map_err(host_error)?;
        Ok(Packet::default())
    }
}

struct Prepared(p::Event);

impl Services {
    pub(super) fn consume_prepared(
        &self,
        call: &Incoming,
        grants: &[(u64, p::Event)],
    ) -> Result<()> {
        if grants.is_empty() {
            return Ok(());
        }
        let _lock = super::super::rpc::lock(&self.prepared_commit);
        let mut used = HashSet::new();
        for (id, event) in grants {
            if !used.insert(*id)
                || !call
                    .host_handle(*id)
                    .and_then(|object| object.downcast::<Prepared>().ok())
                    .is_some_and(|prepared| prepared.0 == *event)
            {
                return Err(error(
                    STATUS_PERMISSION_DENIED,
                    "invalid, spent or mismatched prepared event capability",
                ));
            }
        }
        for id in used {
            call.remove_host_handle(id);
        }
        Ok(())
    }
}

impl extension_registry::Handler<Incoming, Attachment> for Services {
    async fn has_bundle(
        &self,
        _: &Incoming,
        req: Request<h::HasBundleRequest>,
    ) -> Response<h::HasBundleResponse> {
        let present = self
            .host
            .extension_registry()
            .has_bundle(&req.message.bundle)
            .await
            .map_err(host_error)?;
        Ok(Packet::new(h::HasBundleResponse { present }))
    }

    async fn invoke_bundle_api(
        &self,
        incoming: &Incoming,
        req: Request<w::BundleApiCall>,
    ) -> Response<h::InvokeBundleApiResponse> {
        let target = &req.message.bundle;
        let call = decode_api_call(&req)?;
        let (result, offered) = match &self.prepared_api {
            Some(api) => api.invoke(call).await.map_err(host_error)?,
            None => (
                self.host
                    .extension_registry()
                    .invoke_bundle_api(call)
                    .await
                    .map_err(host_error)?,
                Vec::new(),
            ),
        };
        let mut reply = Packet::<h::InvokeBundleApiResponse, _>::default();
        reply.message.result = Some(w::BundleApiResult {
            status: result.status.into(),
            body: Some(json(&mut reply, &result.body)?),
            prepared_event_offers: Vec::new(),
        });
        if !(200..300).contains(&result.status) {
            return Ok(reply);
        }
        if offered.len() > PAGE_ITEMS {
            return Err(error(STATUS_RESOURCE_EXHAUSTED, "too many prepared events"));
        }
        for event in offered {
            let p::Event::Extension {
                bundle, session, ..
            } = &event
            else {
                return Err(invalid("only extension events may be offered"));
            };
            if bundle != target {
                return Err(error(
                    STATUS_PERMISSION_DENIED,
                    "peer offered an event outside its namespace",
                ));
            }
            let encoded = encode_event(&mut reply, &event)?;
            let target_session = session.to_string();
            let token = incoming
                .export_handle(Arc::new(Prepared(event)))
                .ok_or(STATUS_RESOURCE_EXHAUSTED)?;
            reply.message.prepared_events.push(h::PreparedEvent {
                event: Some(encoded),
                capability: Some(w::PreparedEventCapability {
                    token: token.handle_id,
                }),
                session: target_session,
            });
        }
        Ok(reply)
    }

    async fn has_hook(
        &self,
        _: &Incoming,
        req: Request<h::HasHookRequest>,
    ) -> Response<h::HasHookResponse> {
        let present = self
            .host
            .extension_registry()
            .has_hook(
                req.message.session.as_deref().map(parse).transpose()?,
                &req.message.point,
            )
            .await
            .map_err(host_error)?;
        Ok(Packet::new(h::HasHookResponse { present }))
    }

    async fn invoke_hook(
        &self,
        _: &Incoming,
        req: Request<h::InvokeHookRequest>,
    ) -> Response<h::InvokeHookResponse> {
        let output = self
            .host
            .extension_registry()
            .invoke_hook(
                req.message.session.as_deref().map(parse).transpose()?,
                &req.message.point,
                body(&req, &req.message.input)?,
            )
            .await
            .map_err(host_error)?;
        let mut reply = Packet::<h::InvokeHookResponse, _>::default();
        reply.message.output = output
            .as_ref()
            .map(|value| json(&mut reply, value))
            .transpose()?;
        Ok(reply)
    }
}
