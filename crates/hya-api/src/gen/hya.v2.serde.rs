crate::protojson::impl_enum!(AgentEffortSource);
crate::protojson::impl_enum!(AgentModelSource);
crate::protojson::impl_enum!(AuthStatus);
crate::protojson::impl_oneof_msg!(
    deny_unknown: true,
    SetProviderAuthRequest,
    fields: [
        (directory, "directory", "directory", string),
        (provider_id, "providerId", "provider_id", string),
    ],
    oneof: secret => set_provider_auth_request::Secret {
        ("apiKey", "api_key") => ApiKey(plain),
        ("oauth", "oauth") => Oauth(plain),
    }
);
crate::protojson::impl_enum!(InteractionType);
crate::protojson::impl_enum!(RulePermission);
crate::protojson::impl_enum!(ApprovalScope);
crate::protojson::impl_enum!(PermissionGroupDecision);
crate::protojson::impl_oneof_msg!(
    deny_unknown: true,
    RespondInteractionRequest,
    fields: [
        (request, "request", "request", string),
    ],
    oneof: response => respond_interaction_request::Response {
        ("permission", "permission") => Permission(plain),
        ("question", "question") => Question(plain),
        ("permissionGroup", "permission_group") => PermissionGroup(plain),
    }
);
crate::protojson::impl_enum!(FinishReason);
crate::protojson::impl_enum!(FinishCause);
crate::protojson::impl_enum!(Role);
crate::protojson::impl_enum!(ToolExecutionState);
crate::protojson::impl_enum!(TodoStatus);
crate::protojson::impl_oneof_msg!(
    deny_unknown: true,
    PartInfo,
    fields: [
        (id, "id", "id", string),
    ],
    oneof: kind => part_info::Kind {
        ("text", "text") => Text(plain),
        ("reasoning", "reasoning") => Reasoning(plain),
        ("toolCall", "tool_call") => ToolCall(plain),
        ("toolResult", "tool_result") => ToolResult(plain),
        ("attachment", "attachment") => Attachment(plain),
    }
);
crate::protojson::impl_enum!(SessionGrantChange);
crate::protojson::impl_oneof_msg!(
    deny_unknown: true,
    StreamFrame,
    fields: [
    ],
    oneof: frame => stream_frame::Frame {
        ("event", "event") => Event(plain),
        ("resync", "resync") => Resync(plain),
    }
);
crate::protojson::impl_oneof_msg!(
    deny_unknown: true,
    StreamEvent,
    fields: [
        (seq, "seq", "seq", u64),
        (session, "session", "session", string),
        (time_recorded, "timeRecorded", "time_recorded", opt_plain),
    ],
    oneof: payload => stream_event::Payload {
        ("sessionStarted", "session_started") => SessionStarted(plain),
        ("sessionUpdated", "session_updated") => SessionUpdated(plain),
        ("messageStarted", "message_started") => MessageStarted(plain),
        ("messageFinished", "message_finished") => MessageFinished(plain),
        ("partStarted", "part_started") => PartStarted(plain),
        ("partAppended", "part_appended") => PartAppended(plain),
        ("partCompleted", "part_completed") => PartCompleted(plain),
        ("toolStateChanged", "tool_state_changed") => ToolStateChanged(plain),
        ("permissionRequested", "permission_requested") => PermissionRequested(plain),
        ("questionRequested", "question_requested") => QuestionRequested(plain),
        ("interactionResolved", "interaction_resolved") => InteractionResolved(plain),
        ("todoUpdated", "todo_updated") => TodoUpdated(plain),
        ("extensionEvent", "extension_event") => ExtensionEvent(plain),
        ("tokensRecorded", "tokens_recorded") => TokensRecorded(plain),
        ("compactionApplied", "compaction_applied") => CompactionApplied(plain),
        ("sessionDeleted", "session_deleted") => SessionDeleted(plain),
        ("partReplaced", "part_replaced") => PartReplaced(plain),
        ("errorReported", "error_reported") => ErrorReported(plain),
        ("sessionReverted", "session_reverted") => SessionReverted(plain),
        ("partsAdded", "parts_added") => PartsAdded(plain),
        ("catalogUpdated", "catalog_updated") => CatalogUpdated(plain),
        ("serverStopping", "server_stopping") => ServerStopping(plain),
        ("projectsUpdated", "projects_updated") => ProjectsUpdated(plain),
        ("partDeleted", "part_deleted") => PartDeleted(plain),
        ("sessionGrantChanged", "session_grant_changed") => SessionGrantChanged(plain),
    }
);
crate::protojson::impl_enum!(LogLevel);
crate::protojson::impl_enum!(McpServerState);
crate::protojson::impl_oneof_msg!(
    deny_unknown: true,
    AddMcpServerRequest,
    fields: [
        (directory, "directory", "directory", string),
        (name, "name", "name", string),
        (enabled, "enabled", "enabled", opt_plain),
    ],
    oneof: transport => add_mcp_server_request::Transport {
        ("command", "command") => Command(plain),
        ("url", "url") => Url(plain),
    }
);
crate::protojson::impl_enum!(VcsFileStatus);
crate::protojson::impl_enum!(EffortSource);
crate::protojson::impl_enum!(SessionKind);
crate::protojson::impl_oneof_msg!(
    deny_unknown: true,
    PtyClientFrame,
    fields: [
    ],
    oneof: frame => pty_client_frame::Frame {
        ("attach", "attach") => Attach(plain),
        ("input", "input") => Input(bytes),
        ("resize", "resize") => Resize(plain),
        ("ping", "ping") => Ping(plain),
        ("upload", "upload") => Upload(plain),
    }
);
crate::protojson::impl_oneof_msg!(
    deny_unknown: true,
    PtyServerFrame,
    fields: [
    ],
    oneof: frame => pty_server_frame::Frame {
        ("output", "output") => Output(bytes),
        ("exit", "exit") => Exit(i32),
        ("pong", "pong") => Pong(plain),
        ("uploaded", "uploaded") => Uploaded(plain),
        ("uploadFailed", "upload_failed") => UploadFailed(plain),
    }
);
crate::protojson::impl_enum!(RelayState);
crate::protojson::impl_enum!(TurnState);
crate::protojson::impl_oneof_msg!(
    deny_unknown: true,
    CreateTurnRequest,
    fields: [
        (session, "session", "session", string),
    ],
    oneof: kind => create_turn_request::Kind {
        ("prompt", "prompt") => Prompt(plain),
        ("command", "command") => Command(plain),
        ("shell", "shell") => Shell(plain),
    }
);
