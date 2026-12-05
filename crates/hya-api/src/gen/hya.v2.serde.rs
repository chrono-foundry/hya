crate::protojson::impl_de_msg!(
    deny_unknown: true,
    Error,
    fields: [
        (code, "code", "code", plain),
        (message, "message", "message", plain),
    ]
);
crate::protojson::impl_de_msg!(
    deny_unknown: true,
    PageRequest,
    fields: [
        (cursor, "cursor", "cursor", plain),
        (limit, "limit", "limit", num),
    ]
);
crate::protojson::impl_de_msg!(
    deny_unknown: true,
    PageInfo,
    fields: [
        (next_cursor, "nextCursor", "next_cursor", plain),
        (has_more, "hasMore", "has_more", plain),
    ]
);
crate::protojson::impl_enum!(AgentEffortSource);
crate::protojson::impl_enum!(AgentModelSource);
crate::protojson::impl_de_msg!(
    deny_unknown: true,
    SetAgentEffortRequest,
    fields: [
        (agent_id, "agentId", "agent_id", plain),
        (effort, "effort", "effort", plain),
        (directory, "directory", "directory", plain),
    ]
);
crate::protojson::impl_de_msg!(
    deny_unknown: true,
    AgentEffort,
    fields: [
        (agent_id, "agentId", "agent_id", plain),
        (effort, "effort", "effort", plain),
    ]
);
crate::protojson::impl_de_msg!(
    deny_unknown: true,
    ModelEffortPreference,
    fields: [
        (provider_id, "providerId", "provider_id", plain),
        (model_id, "modelId", "model_id", plain),
        (effort, "effort", "effort", plain),
        (updated_at, "updatedAt", "updated_at", num),
    ]
);
crate::protojson::impl_de_msg!(
    deny_unknown: true,
    ListModelEffortPreferencesRequest,
    fields: [
    ]
);
crate::protojson::impl_de_msg!(
    deny_unknown: true,
    ListModelEffortPreferencesResponse,
    fields: [
        (preferences, "preferences", "preferences", plain),
    ]
);
crate::protojson::impl_de_msg!(
    deny_unknown: true,
    SetModelEffortPreferenceRequest,
    fields: [
        (provider_id, "providerId", "provider_id", plain),
        (model_id, "modelId", "model_id", plain),
        (effort, "effort", "effort", plain),
    ]
);
crate::protojson::impl_de_msg!(
    deny_unknown: true,
    AgentModelSelection,
    fields: [
        (provider_id, "providerId", "provider_id", plain),
        (model_id, "modelId", "model_id", plain),
    ]
);
crate::protojson::impl_de_msg!(
    deny_unknown: true,
    AgentModelState,
    fields: [
        (agent_id, "agentId", "agent_id", plain),
        (description, "description", "description", plain),
        (mode, "mode", "mode", plain),
        (hidden, "hidden", "hidden", plain),
        (configured, "configured", "configured", plain),
        (settable, "settable", "settable", plain),
        (preference, "preference", "preference", opt_plain),
        (preference_available, "preferenceAvailable", "preference_available", plain),
        (effective, "effective", "effective", opt_plain),
        (source, "source", "source", enum(crate::v2::AgentModelSource)),
        (configuration, "configuration", "configuration", opt_plain),
        (session_override, "sessionOverride", "session_override", opt_plain),
        (effort, "effort", "effort", plain),
        (effort_source, "effortSource", "effort_source", enum(crate::v2::AgentEffortSource)),
        (configuration_path, "configurationPath", "configuration_path", plain),
    ]
);
crate::protojson::impl_de_msg!(
    deny_unknown: true,
    ListAgentModelsRequest,
    fields: [
        (directory, "directory", "directory", plain),
        (session, "session", "session", plain),
    ]
);
crate::protojson::impl_de_msg!(
    deny_unknown: true,
    ListAgentModelsResponse,
    fields: [
        (agents, "agents", "agents", plain),
    ]
);
crate::protojson::impl_de_msg!(
    deny_unknown: true,
    SetAgentModelRequest,
    fields: [
        (directory, "directory", "directory", plain),
        (session, "session", "session", plain),
        (agent_id, "agentId", "agent_id", plain),
        (preference, "preference", "preference", opt_plain),
    ]
);
crate::protojson::impl_de_msg!(
    deny_unknown: true,
    SaveAgentModelConfigurationRequest,
    fields: [
        (directory, "directory", "directory", plain),
        (session, "session", "session", plain),
        (agent_id, "agentId", "agent_id", plain),
        (model, "model", "model", opt_plain),
    ]
);
crate::protojson::impl_enum!(AuthStatus);
crate::protojson::impl_de_msg!(
    deny_unknown: true,
    ModelRef,
    fields: [
        (provider_id, "providerId", "provider_id", plain),
        (model_id, "modelId", "model_id", plain),
        (variant, "variant", "variant", plain),
    ]
);
crate::protojson::impl_de_msg!(
    deny_unknown: true,
    ListAgentsRequest,
    fields: [
        (directory, "directory", "directory", plain),
        (page, "page", "page", opt_plain),
    ]
);
crate::protojson::impl_de_msg!(
    deny_unknown: true,
    AgentSummary,
    fields: [
        (name, "name", "name", plain),
        (model, "model", "model", opt_plain),
        (description, "description", "description", plain),
        (hidden, "hidden", "hidden", plain),
    ]
);
crate::protojson::impl_de_msg!(
    deny_unknown: true,
    ListAgentsResponse,
    fields: [
        (agents, "agents", "agents", plain),
        (page, "page", "page", opt_plain),
    ]
);
crate::protojson::impl_de_msg!(
    deny_unknown: true,
    ListModelsRequest,
    fields: [
        (directory, "directory", "directory", plain),
        (provider_id, "providerId", "provider_id", plain),
        (page, "page", "page", opt_plain),
    ]
);
crate::protojson::impl_de_msg!(
    deny_unknown: true,
    ModelSummary,
    fields: [
        (id, "id", "id", plain),
        (provider_id, "providerId", "provider_id", plain),
        (model_id, "modelId", "model_id", plain),
        (display_name, "displayName", "display_name", plain),
        (reasoning, "reasoning", "reasoning", opt_plain),
        (auth, "auth", "auth", enum(crate::v2::AuthStatus)),
        (context_limit, "contextLimit", "context_limit", num),
        (output_limit, "outputLimit", "output_limit", num),
        (source, "source", "source", plain),
        (image_input, "imageInput", "image_input", opt_plain),
        (reasoning_variants, "reasoningVariants", "reasoning_variants", plain),
        (reasoning_default, "reasoningDefault", "reasoning_default", opt_plain),
    ]
);
crate::protojson::impl_de_msg!(
    deny_unknown: true,
    ListModelsResponse,
    fields: [
        (models, "models", "models", plain),
        (page, "page", "page", opt_plain),
    ]
);
crate::protojson::impl_de_msg!(
    deny_unknown: true,
    ListProvidersRequest,
    fields: [
        (directory, "directory", "directory", plain),
        (page, "page", "page", opt_plain),
    ]
);
crate::protojson::impl_de_msg!(
    deny_unknown: true,
    ProviderSummary,
    fields: [
        (id, "id", "id", plain),
        (name, "name", "name", plain),
        (auth, "auth", "auth", enum(crate::v2::AuthStatus)),
        (website, "website", "website", plain),
        (result, "result", "result", plain),
        (kind, "kind", "kind", plain),
        (base_url, "baseUrl", "base_url", plain),
        (key_source, "keySource", "key_source", plain),
        (model_count, "modelCount", "model_count", num),
    ]
);
crate::protojson::impl_de_msg!(
    deny_unknown: true,
    ListProvidersResponse,
    fields: [
        (providers, "providers", "providers", plain),
        (page, "page", "page", opt_plain),
        (protocols, "protocols", "protocols", plain),
    ]
);
crate::protojson::impl_de_msg!(
    deny_unknown: true,
    ProviderProtocol,
    fields: [
        (kind, "kind", "kind", plain),
        (description, "description", "description", plain),
        (supports_oauth, "supportsOauth", "supports_oauth", plain),
    ]
);
crate::protojson::impl_de_msg!(
    deny_unknown: true,
    GetProviderRequest,
    fields: [
        (directory, "directory", "directory", plain),
        (provider_id, "providerId", "provider_id", plain),
    ]
);
crate::protojson::impl_de_msg!(
    deny_unknown: true,
    ProviderInfo,
    fields: [
        (summary, "summary", "summary", opt_plain),
        (models, "models", "models", plain),
        (supports_api_key, "supportsApiKey", "supports_api_key", plain),
        (supports_oauth, "supportsOauth", "supports_oauth", plain),
    ]
);
crate::protojson::impl_de_msg!(
    deny_unknown: true,
    UpsertProviderRequest,
    fields: [
        (directory, "directory", "directory", plain),
        (provider_id, "providerId", "provider_id", plain),
        (kind, "kind", "kind", plain),
        (base_url, "baseUrl", "base_url", plain),
        (api_key, "apiKey", "api_key", opt_plain),
    ]
);
crate::protojson::impl_de_msg!(
    deny_unknown: true,
    RefreshProviderRequest,
    fields: [
        (directory, "directory", "directory", plain),
        (provider_id, "providerId", "provider_id", plain),
    ]
);
crate::protojson::impl_de_msg!(
    deny_unknown: true,
    RefreshBundlesRequest,
    fields: [
        (directory, "directory", "directory", plain),
        (session, "session", "session", opt_plain),
    ]
);
crate::protojson::impl_de_msg!(
    deny_unknown: true,
    RefreshBundlesResponse,
    fields: [
        (generation, "generation", "generation", num),
        (bundles, "bundles", "bundles", plain),
        (errors, "errors", "errors", plain),
        (scope, "scope", "scope", plain),
        (session_idle_secs, "sessionIdleSecs", "session_idle_secs", opt_num),
    ]
);
crate::protojson::impl_de_msg!(
    deny_unknown: true,
    RefreshedBundle,
    fields: [
        (id, "id", "id", plain),
        (version, "version", "version", plain),
        (prepared_digest, "preparedDigest", "prepared_digest", plain),
        (scope, "scope", "scope", plain),
    ]
);
crate::protojson::impl_de_msg!(
    deny_unknown: true,
    BundleRefreshError,
    fields: [
        (bundle_id, "bundleId", "bundle_id", plain),
        (message, "message", "message", plain),
    ]
);
crate::protojson::impl_de_msg!(
    deny_unknown: true,
    ListBundlesRequest,
    fields: [
        (directory, "directory", "directory", plain),
    ]
);
crate::protojson::impl_de_msg!(
    deny_unknown: true,
    ListBundlesResponse,
    fields: [
        (bundles, "bundles", "bundles", plain),
    ]
);
crate::protojson::impl_de_msg!(
    deny_unknown: true,
    BundleSummary,
    fields: [
        (id, "id", "id", plain),
        (version, "version", "version", plain),
        (publisher, "publisher", "publisher", plain),
        (scope, "scope", "scope", plain),
        (kind, "kind", "kind", plain),
        (state, "state", "state", plain),
        (enabled, "enabled", "enabled", plain),
        (removable, "removable", "removable", plain),
        (description, "description", "description", plain),
        (prepared_digest, "preparedDigest", "prepared_digest", plain),
        (error, "error", "error", plain),
        (components, "components", "components", opt_plain),
    ]
);
crate::protojson::impl_de_msg!(
    deny_unknown: true,
    BundleComponents,
    fields: [
        (agents, "agents", "agents", plain),
        (skills, "skills", "skills", plain),
        (tools, "tools", "tools", plain),
        (mcp_servers, "mcpServers", "mcp_servers", plain),
        (permission_modes, "permissionModes", "permission_modes", plain),
        (apis, "apis", "apis", plain),
        (hooks, "hooks", "hooks", num),
        (tui, "tui", "tui", plain),
        (tui_permissions, "tuiPermissions", "tui_permissions", plain),
    ]
);
crate::protojson::impl_de_msg!(
    deny_unknown: true,
    InstallBundleRequest,
    fields: [
        (directory, "directory", "directory", plain),
        (path, "path", "path", plain),
        (project, "project", "project", plain),
        (overwrite, "overwrite", "overwrite", plain),
    ]
);
crate::protojson::impl_de_msg!(
    deny_unknown: true,
    UninstallBundleRequest,
    fields: [
        (directory, "directory", "directory", plain),
        (bundle_id, "bundleId", "bundle_id", plain),
        (project, "project", "project", plain),
    ]
);
crate::protojson::impl_de_msg!(
    deny_unknown: true,
    SetBundleEnabledRequest,
    fields: [
        (directory, "directory", "directory", plain),
        (bundle_id, "bundleId", "bundle_id", plain),
        (enabled, "enabled", "enabled", plain),
    ]
);
crate::protojson::impl_de_msg!(
    deny_unknown: true,
    BundleChange,
    fields: [
        (bundle_id, "bundleId", "bundle_id", plain),
        (refresh, "refresh", "refresh", opt_plain),
    ]
);
crate::protojson::impl_de_msg!(
    deny_unknown: true,
    SetProviderModelRequest,
    fields: [
        (directory, "directory", "directory", plain),
        (provider_id, "providerId", "provider_id", plain),
        (model_id, "modelId", "model_id", plain),
        (display_name, "displayName", "display_name", opt_plain),
        (context_limit, "contextLimit", "context_limit", opt_num),
        (output_limit, "outputLimit", "output_limit", opt_num),
        (reasoning, "reasoning", "reasoning", opt_plain),
    ]
);
crate::protojson::impl_de_msg!(
    deny_unknown: true,
    RemoveProviderModelRequest,
    fields: [
        (directory, "directory", "directory", plain),
        (provider_id, "providerId", "provider_id", plain),
        (model_id, "modelId", "model_id", plain),
    ]
);
crate::protojson::impl_de_msg!(
    deny_unknown: true,
    DiscoveryOutcome,
    fields: [
        (ok, "ok", "ok", plain),
        (result, "result", "result", plain),
        (error_message, "errorMessage", "error_message", plain),
        (model_count, "modelCount", "model_count", num),
    ]
);
crate::protojson::impl_de_msg!(
    deny_unknown: true,
    ProviderUpdate,
    fields: [
        (provider, "provider", "provider", opt_plain),
        (discovery, "discovery", "discovery", opt_plain),
    ]
);
crate::protojson::impl_de_msg!(
    deny_unknown: true,
    TestProviderModelRequest,
    fields: [
        (directory, "directory", "directory", plain),
        (provider_id, "providerId", "provider_id", plain),
        (model_id, "modelId", "model_id", plain),
    ]
);
crate::protojson::impl_de_msg!(
    deny_unknown: true,
    TestProviderModelResponse,
    fields: [
        (ok, "ok", "ok", plain),
        (text, "text", "text", plain),
        (finish_reason, "finishReason", "finish_reason", plain),
        (error_code, "errorCode", "error_code", plain),
        (error_message, "errorMessage", "error_message", plain),
        (latency_ms, "latencyMs", "latency_ms", num),
    ]
);
crate::protojson::impl_de_msg!(
    deny_unknown: true,
    ListCommandsRequest,
    fields: [
        (directory, "directory", "directory", plain),
        (page, "page", "page", opt_plain),
        (session, "session", "session", plain),
    ]
);
crate::protojson::impl_de_msg!(
    deny_unknown: true,
    CommandSummary,
    fields: [
        (name, "name", "name", plain),
        (description, "description", "description", plain),
        (argument_hint, "argumentHint", "argument_hint", plain),
        (hints, "hints", "hints", plain),
        (source, "source", "source", plain),
        (template, "template", "template", plain),
        (agent, "agent", "agent", plain),
        (model, "model", "model", plain),
        (subtask, "subtask", "subtask", opt_plain),
        (scope, "scope", "scope", plain),
    ]
);
crate::protojson::impl_de_msg!(
    deny_unknown: true,
    ListCommandsResponse,
    fields: [
        (commands, "commands", "commands", plain),
        (page, "page", "page", opt_plain),
        (diagnostics, "diagnostics", "diagnostics", plain),
    ]
);
crate::protojson::impl_de_msg!(
    deny_unknown: true,
    CatalogDiagnostic,
    fields: [
        (path, "path", "path", plain),
        (kind, "kind", "kind", plain),
        (message, "message", "message", plain),
    ]
);
crate::protojson::impl_de_msg!(
    deny_unknown: true,
    ListSkillsRequest,
    fields: [
        (directory, "directory", "directory", plain),
        (page, "page", "page", opt_plain),
        (session, "session", "session", plain),
    ]
);
crate::protojson::impl_de_msg!(
    deny_unknown: true,
    SkillSummary,
    fields: [
        (name, "name", "name", plain),
        (description, "description", "description", plain),
        (source, "source", "source", plain),
        (content, "content", "content", plain),
        (location, "location", "location", plain),
        (disable_model_invocation, "disableModelInvocation", "disable_model_invocation", plain),
        (bundle_id, "bundleId", "bundle_id", plain),
    ]
);
crate::protojson::impl_de_msg!(
    deny_unknown: true,
    ListSkillsResponse,
    fields: [
        (skills, "skills", "skills", plain),
        (page, "page", "page", opt_plain),
        (diagnostics, "diagnostics", "diagnostics", plain),
    ]
);
crate::protojson::impl_de_msg!(
    deny_unknown: true,
    ListToolsRequest,
    fields: [
        (directory, "directory", "directory", plain),
        (page, "page", "page", opt_plain),
    ]
);
crate::protojson::impl_de_msg!(
    deny_unknown: true,
    ToolSummary,
    fields: [
        (name, "name", "name", plain),
        (description, "description", "description", plain),
        (kind, "kind", "kind", plain),
        (hidden, "hidden", "hidden", plain),
    ]
);
crate::protojson::impl_de_msg!(
    deny_unknown: true,
    ListToolsResponse,
    fields: [
        (tools, "tools", "tools", plain),
        (page, "page", "page", opt_plain),
    ]
);
crate::protojson::impl_de_msg!(
    deny_unknown: true,
    ListPermissionModesRequest,
    fields: [
        (directory, "directory", "directory", plain),
        (session, "session", "session", plain),
    ]
);
crate::protojson::impl_de_msg!(
    deny_unknown: true,
    PermissionModeSummary,
    fields: [
        (id, "id", "id", plain),
        (title, "title", "title", plain),
        (description, "description", "description", plain),
        (source, "source", "source", plain),
    ]
);
crate::protojson::impl_de_msg!(
    deny_unknown: true,
    ListPermissionModesResponse,
    fields: [
        (modes, "modes", "modes", plain),
    ]
);
crate::protojson::impl_de_msg!(
    deny_unknown: true,
    ListTuiExtensionsRequest,
    fields: [
        (directory, "directory", "directory", plain),
    ]
);
crate::protojson::impl_de_msg!(
    deny_unknown: true,
    TuiExtensionDescriptor,
    fields: [
        (bundle_id, "bundleId", "bundle_id", plain),
        (bundle_version, "bundleVersion", "bundle_version", plain),
        (prepared_digest, "preparedDigest", "prepared_digest", plain),
        (api_version, "apiVersion", "api_version", num),
        (entry, "entry", "entry", plain),
        (sdk, "sdk", "sdk", plain),
        (permissions, "permissions", "permissions", plain),
        (files, "files", "files", plain),
        (first_party, "firstParty", "first_party", plain),
        (cached, "cached", "cached", plain),
    ]
);
crate::protojson::impl_de_msg!(
    deny_unknown: true,
    TuiExtensionFile,
    fields: [
        (path, "path", "path", plain),
        (sha256, "sha256", "sha256", plain),
        (content, "content", "content", plain),
    ]
);
crate::protojson::impl_de_msg!(
    deny_unknown: true,
    ListTuiExtensionsResponse,
    fields: [
        (extensions, "extensions", "extensions", plain),
    ]
);
crate::protojson::impl_de_msg!(
    deny_unknown: true,
    ListProviderAuthRequest,
    fields: [
    ]
);
crate::protojson::impl_de_msg!(
    deny_unknown: true,
    ListProviderAuthResponse,
    fields: [
        (provider_ids, "providerIds", "provider_ids", plain),
    ]
);
crate::protojson::impl_de_msg!(
    deny_unknown: true,
    OauthTokens,
    fields: [
        (access_token, "accessToken", "access_token", plain),
        (refresh_token, "refreshToken", "refresh_token", plain),
        (expires_at, "expiresAt", "expires_at", num),
    ]
);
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
crate::protojson::impl_de_msg!(
    deny_unknown: true,
    SetProviderAuthResponse,
    fields: [
        (status, "status", "status", enum(crate::v2::AuthStatus)),
        (provider, "provider", "provider", opt_plain),
        (discovery, "discovery", "discovery", opt_plain),
    ]
);
crate::protojson::impl_de_msg!(
    deny_unknown: true,
    RemoveProviderAuthRequest,
    fields: [
        (directory, "directory", "directory", plain),
        (provider_id, "providerId", "provider_id", plain),
    ]
);
crate::protojson::impl_de_msg!(
    deny_unknown: true,
    RemoveProviderAuthResponse,
    fields: [
        (provider, "provider", "provider", opt_plain),
    ]
);
crate::protojson::impl_de_msg!(
    deny_unknown: true,
    ListBundleApisRequest,
    fields: [
        (directory, "directory", "directory", plain),
        (session, "session", "session", plain),
    ]
);
crate::protojson::impl_de_msg!(
    deny_unknown: true,
    BundleApiInfo,
    fields: [
        (bundle, "bundle", "bundle", plain),
        (api, "api", "api", plain),
        (method, "method", "method", plain),
        (scope, "scope", "scope", plain),
        (path, "path", "path", plain),
        (description, "description", "description", plain),
        (request_schema, "requestSchema", "request_schema", opt_plain),
        (response_schema, "responseSchema", "response_schema", opt_plain),
    ]
);
crate::protojson::impl_de_msg!(
    deny_unknown: true,
    ListBundleApisResponse,
    fields: [
        (apis, "apis", "apis", plain),
    ]
);
crate::protojson::impl_de_msg!(
    deny_unknown: true,
    InvokeSessionBundleApiRequest,
    fields: [
        (session, "session", "session", plain),
        (bundle, "bundle", "bundle", plain),
        (method, "method", "method", plain),
        (path, "path", "path", plain),
        (query, "query", "query", plain),
        (body, "body", "body", opt_plain),
        (body_json, "bodyJson", "body_json", opt_bytes),
    ]
);
crate::protojson::impl_de_msg!(
    deny_unknown: true,
    InvokeGlobalBundleApiRequest,
    fields: [
        (bundle, "bundle", "bundle", plain),
        (method, "method", "method", plain),
        (path, "path", "path", plain),
        (query, "query", "query", plain),
        (body, "body", "body", opt_plain),
        (body_json, "bodyJson", "body_json", opt_bytes),
    ]
);
crate::protojson::impl_de_msg!(
    deny_unknown: true,
    BundleApiResponse,
    fields: [
        (bundle, "bundle", "bundle", plain),
        (api, "api", "api", plain),
        (status, "status", "status", num),
        (content_type, "contentType", "content_type", plain),
        (body, "body", "body", opt_plain),
        (body_json, "bodyJson", "body_json", opt_bytes),
    ]
);
crate::protojson::impl_enum!(InteractionType);
crate::protojson::impl_enum!(RulePermission);
crate::protojson::impl_enum!(ApprovalScope);
crate::protojson::impl_enum!(PermissionGroupDecision);
crate::protojson::impl_de_msg!(
    deny_unknown: true,
    Interaction,
    fields: [
        (id, "id", "id", plain),
        (session, "session", "session", plain),
        (r#type, "type", "type", enum(crate::v2::InteractionType)),
        (title, "title", "title", plain),
        (detail, "detail", "detail", plain),
        (options, "options", "options", plain),
        (payload, "payload", "payload", opt_plain),
        (time_created, "timeCreated", "time_created", opt_plain),
        (group, "group", "group", opt_plain),
    ]
);
crate::protojson::impl_de_msg!(
    deny_unknown: true,
    ListInteractionsRequest,
    fields: [
        (directory, "directory", "directory", plain),
        (session, "session", "session", plain),
        (r#type, "type", "type", enum(crate::v2::InteractionType)),
        (page, "page", "page", opt_plain),
    ]
);
crate::protojson::impl_de_msg!(
    deny_unknown: true,
    ListInteractionsResponse,
    fields: [
        (interactions, "interactions", "interactions", plain),
        (page, "page", "page", opt_plain),
    ]
);
crate::protojson::impl_de_msg!(
    deny_unknown: true,
    PermissionResponse,
    fields: [
        (allowed, "allowed", "allowed", plain),
        (persist, "persist", "persist", plain),
    ]
);
crate::protojson::impl_de_msg!(
    deny_unknown: true,
    QuestionResponse,
    fields: [
        (answer, "answer", "answer", plain),
        (rejected, "rejected", "rejected", plain),
    ]
);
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
crate::protojson::impl_de_msg!(
    deny_unknown: true,
    RespondInteractionResponse,
    fields: [
        (applied, "applied", "applied", plain),
    ]
);
crate::protojson::impl_de_msg!(
    deny_unknown: true,
    SavedRule,
    fields: [
        (id, "id", "id", plain),
        (permission, "permission", "permission", enum(crate::v2::RulePermission)),
        (tool, "tool", "tool", plain),
        (pattern, "pattern", "pattern", plain),
        (time_created, "timeCreated", "time_created", opt_plain),
        (project_id, "projectId", "project_id", plain),
        (rule, "rule", "rule", opt_plain),
        (bucket, "bucket", "bucket", opt_plain),
        (project_path, "projectPath", "project_path", opt_plain),
    ]
);
crate::protojson::impl_de_msg!(
    deny_unknown: true,
    ListSavedRulesRequest,
    fields: [
        (directory, "directory", "directory", plain),
        (page, "page", "page", opt_plain),
    ]
);
crate::protojson::impl_de_msg!(
    deny_unknown: true,
    ListSavedRulesResponse,
    fields: [
        (rules, "rules", "rules", plain),
        (page, "page", "page", opt_plain),
    ]
);
crate::protojson::impl_de_msg!(
    deny_unknown: true,
    DeleteSavedRuleRequest,
    fields: [
        (directory, "directory", "directory", plain),
        (rule, "rule", "rule", plain),
    ]
);
crate::protojson::impl_de_msg!(
    deny_unknown: true,
    DeleteSavedRuleResponse,
    fields: [
    ]
);
crate::protojson::impl_de_msg!(
    deny_unknown: true,
    PermissionGroupMember,
    fields: [
        (id, "id", "id", plain),
        (message_id, "messageId", "message_id", plain),
        (call_id, "callId", "call_id", plain),
        (action, "action", "action", plain),
        (resource, "resource", "resource", plain),
        (tool, "tool", "tool", plain),
        (input, "input", "input", opt_plain),
    ]
);
crate::protojson::impl_de_msg!(
    deny_unknown: true,
    PermissionGroupInfo,
    fields: [
        (group_key, "groupKey", "group_key", plain),
        (group_pattern, "groupPattern", "group_pattern", plain),
        (effect_class, "effectClass", "effect_class", plain),
        (member_count, "memberCount", "member_count", num),
        (sample_members, "sampleMembers", "sample_members", plain),
        (available_scopes, "availableScopes", "available_scopes", vec_enum(crate::v2::ApprovalScope)),
    ]
);
crate::protojson::impl_de_msg!(
    deny_unknown: true,
    PermissionGroupResponse,
    fields: [
        (decision, "decision", "decision", enum(crate::v2::PermissionGroupDecision)),
        (scope, "scope", "scope", enum(crate::v2::ApprovalScope)),
        (budget, "budget", "budget", opt_num),
    ]
);
crate::protojson::impl_de_msg!(
    deny_unknown: true,
    ListInteractionMembersRequest,
    fields: [
        (request, "request", "request", plain),
        (page, "page", "page", opt_plain),
    ]
);
crate::protojson::impl_de_msg!(
    deny_unknown: true,
    ListInteractionMembersResponse,
    fields: [
        (members, "members", "members", plain),
        (page, "page", "page", opt_plain),
    ]
);
crate::protojson::impl_de_msg!(
    deny_unknown: true,
    SessionGrant,
    fields: [
        (id, "id", "id", plain),
        (session, "session", "session", plain),
        (tool_or_effect, "toolOrEffect", "tool_or_effect", plain),
        (pattern, "pattern", "pattern", plain),
        (remaining_budget, "remainingBudget", "remaining_budget", opt_num),
        (scope, "scope", "scope", enum(crate::v2::ApprovalScope)),
    ]
);
crate::protojson::impl_de_msg!(
    deny_unknown: true,
    ListSessionGrantsRequest,
    fields: [
        (session, "session", "session", plain),
        (page, "page", "page", opt_plain),
    ]
);
crate::protojson::impl_de_msg!(
    deny_unknown: true,
    ListSessionGrantsResponse,
    fields: [
        (grants, "grants", "grants", plain),
        (page, "page", "page", opt_plain),
    ]
);
crate::protojson::impl_de_msg!(
    deny_unknown: true,
    RevokeSessionGrantRequest,
    fields: [
        (grant, "grant", "grant", plain),
        (session, "session", "session", plain),
    ]
);
crate::protojson::impl_de_msg!(
    deny_unknown: true,
    RevokeSessionGrantResponse,
    fields: [
        (revoked, "revoked", "revoked", plain),
    ]
);
crate::protojson::impl_enum!(FinishReason);
crate::protojson::impl_enum!(FinishCause);
crate::protojson::impl_enum!(Role);
crate::protojson::impl_enum!(ToolExecutionState);
crate::protojson::impl_enum!(TodoStatus);
crate::protojson::impl_de_msg!(
    deny_unknown: true,
    TokenUsage,
    fields: [
        (input, "input", "input", num),
        (output, "output", "output", num),
        (reasoning, "reasoning", "reasoning", num),
        (cache_read, "cacheRead", "cache_read", num),
        (cache_write, "cacheWrite", "cache_write", num),
        (reasoning_unknown, "reasoningUnknown", "reasoning_unknown", plain),
    ]
);
crate::protojson::impl_de_msg!(
    deny_unknown: true,
    TextPart,
    fields: [
        (text, "text", "text", plain),
    ]
);
crate::protojson::impl_de_msg!(
    deny_unknown: true,
    ReasoningPart,
    fields: [
        (text, "text", "text", plain),
        (variant, "variant", "variant", plain),
    ]
);
crate::protojson::impl_de_msg!(
    deny_unknown: true,
    ToolCallPart,
    fields: [
        (call_id, "callId", "call_id", plain),
        (tool, "tool", "tool", plain),
        (input_json, "inputJson", "input_json", plain),
        (state, "state", "state", enum(crate::v2::ToolExecutionState)),
        (error_code, "errorCode", "error_code", plain),
        (error_message, "errorMessage", "error_message", plain),
        (output_json, "outputJson", "output_json", plain),
        (duration_ms, "durationMs", "duration_ms", num),
    ]
);
crate::protojson::impl_de_msg!(
    deny_unknown: true,
    ToolResultPart,
    fields: [
        (call_id, "callId", "call_id", plain),
        (output, "output", "output", plain),
        (error_code, "errorCode", "error_code", plain),
        (error_message, "errorMessage", "error_message", plain),
    ]
);
crate::protojson::impl_de_msg!(
    deny_unknown: true,
    AttachmentPart,
    fields: [
        (name, "name", "name", plain),
        (mime, "mime", "mime", plain),
        (data, "data", "data", bytes),
        (path, "path", "path", plain),
        (size, "size", "size", num),
    ]
);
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
crate::protojson::impl_de_msg!(
    deny_unknown: true,
    MessageInfo,
    fields: [
        (id, "id", "id", plain),
        (session, "session", "session", plain),
        (role, "role", "role", enum(crate::v2::Role)),
        (agent, "agent", "agent", plain),
        (model, "model", "model", plain),
        (finish, "finish", "finish", enum(crate::v2::FinishReason)),
        (parts, "parts", "parts", plain),
        (time_created, "timeCreated", "time_created", opt_plain),
        (time_updated, "timeUpdated", "time_updated", opt_plain),
        (finish_cause, "finishCause", "finish_cause", enum(crate::v2::FinishCause)),
        (error, "error", "error", opt_plain),
        (usage, "usage", "usage", opt_plain),
        (round_usage, "roundUsage", "round_usage", opt_plain),
    ]
);
crate::protojson::impl_de_msg!(
    deny_unknown: true,
    MessageError,
    fields: [
        (code, "code", "code", plain),
        (message, "message", "message", plain),
    ]
);
crate::protojson::impl_de_msg!(
    deny_unknown: true,
    ListMessagesRequest,
    fields: [
        (session, "session", "session", plain),
        (page, "page", "page", opt_plain),
        (tail, "tail", "tail", num),
        (before, "before", "before", plain),
    ]
);
crate::protojson::impl_de_msg!(
    deny_unknown: true,
    ListMessagesResponse,
    fields: [
        (messages, "messages", "messages", plain),
        (page, "page", "page", opt_plain),
    ]
);
crate::protojson::impl_de_msg!(
    deny_unknown: true,
    GetMessageRequest,
    fields: [
        (session, "session", "session", plain),
        (message, "message", "message", plain),
    ]
);
crate::protojson::impl_de_msg!(
    deny_unknown: true,
    DeleteMessagePartRequest,
    fields: [
        (session, "session", "session", plain),
        (message, "message", "message", plain),
        (part, "part", "part", plain),
    ]
);
crate::protojson::impl_de_msg!(
    deny_unknown: true,
    DeleteMessagePartResponse,
    fields: [
    ]
);
crate::protojson::impl_de_msg!(
    deny_unknown: true,
    TodoItem,
    fields: [
        (id, "id", "id", plain),
        (content, "content", "content", plain),
        (status, "status", "status", enum(crate::v2::TodoStatus)),
    ]
);
crate::protojson::impl_de_msg!(
    deny_unknown: true,
    GetSessionTodoRequest,
    fields: [
        (session, "session", "session", plain),
    ]
);
crate::protojson::impl_de_msg!(
    deny_unknown: true,
    TodoList,
    fields: [
        (items, "items", "items", plain),
    ]
);
crate::protojson::impl_de_msg!(
    deny_unknown: true,
    RevertedFile,
    fields: [
        (path, "path", "path", plain),
        (action, "action", "action", plain),
        (reason, "reason", "reason", plain),
    ]
);
crate::protojson::impl_enum!(SessionGrantChange);
crate::protojson::impl_de_msg!(
    deny_unknown: true,
    ListEventsRequest,
    fields: [
        (session, "session", "session", plain),
        (since_seq, "sinceSeq", "since_seq", num),
        (limit, "limit", "limit", num),
        (include_raw, "includeRaw", "include_raw", plain),
    ]
);
crate::protojson::impl_de_msg!(
    deny_unknown: true,
    ListEventsResponse,
    fields: [
        (session, "session", "session", plain),
        (events, "events", "events", plain),
        (next_seq, "nextSeq", "next_seq", num),
        (raw_envelopes, "rawEnvelopes", "raw_envelopes", plain),
    ]
);
crate::protojson::impl_de_msg!(
    deny_unknown: true,
    StreamSessionEventsRequest,
    fields: [
        (session, "session", "session", plain),
        (since_seq, "sinceSeq", "since_seq", num),
        (include_descendants, "includeDescendants", "include_descendants", plain),
    ]
);
crate::protojson::impl_de_msg!(
    deny_unknown: true,
    StreamGlobalEventsRequest,
    fields: [
        (directory, "directory", "directory", plain),
        (since_seq, "sinceSeq", "since_seq", num),
        (interactions_only, "interactionsOnly", "interactions_only", plain),
    ]
);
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
crate::protojson::impl_de_msg!(
    deny_unknown: true,
    ResyncFrame,
    fields: [
        (last_seq, "lastSeq", "last_seq", num),
    ]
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
crate::protojson::impl_de_msg!(
    deny_unknown: true,
    ExtensionEvent,
    fields: [
        (session_id, "sessionId", "session_id", plain),
        (bundle, "bundle", "bundle", plain),
        (kind, "kind", "kind", plain),
        (payload, "payload", "payload", opt_plain),
    ]
);
crate::protojson::impl_de_msg!(
    deny_unknown: true,
    CatalogUpdated,
    fields: [
        (project_id, "projectId", "project_id", plain),
    ]
);
crate::protojson::impl_de_msg!(
    deny_unknown: true,
    ProjectsUpdated,
    fields: [
    ]
);
crate::protojson::impl_de_msg!(
    deny_unknown: true,
    ServerStopping,
    fields: [
        (reason, "reason", "reason", plain),
    ]
);
crate::protojson::impl_de_msg!(
    deny_unknown: true,
    PartsAdded,
    fields: [
        (message, "message", "message", plain),
        (parts, "parts", "parts", plain),
    ]
);
crate::protojson::impl_de_msg!(
    deny_unknown: true,
    PartDeleted,
    fields: [
        (message, "message", "message", plain),
        (part, "part", "part", plain),
    ]
);
crate::protojson::impl_de_msg!(
    deny_unknown: true,
    SessionReverted,
    fields: [
        (message_id, "messageId", "message_id", plain),
        (undone, "undone", "undone", plain),
        (files, "files", "files", plain),
    ]
);
crate::protojson::impl_de_msg!(
    deny_unknown: true,
    SessionStarted,
    fields: [
        (agent, "agent", "agent", plain),
        (model, "model", "model", plain),
        (workdir, "workdir", "workdir", plain),
        (parent, "parent", "parent", plain),
    ]
);
crate::protojson::impl_de_msg!(
    deny_unknown: true,
    SessionUpdated,
    fields: [
        (title, "title", "title", opt_plain),
        (model, "model", "model", opt_plain),
        (agent, "agent", "agent", opt_plain),
        (background, "background", "background", opt_plain),
        (permission_mode, "permissionMode", "permission_mode", opt_plain),
        (archived, "archived", "archived", opt_plain),
        (busy, "busy", "busy", opt_plain),
    ]
);
crate::protojson::impl_de_msg!(
    deny_unknown: true,
    SessionDeleted,
    fields: [
    ]
);
crate::protojson::impl_de_msg!(
    deny_unknown: true,
    MessageStarted,
    fields: [
        (message, "message", "message", plain),
        (role, "role", "role", enum(crate::v2::Role)),
        (agent, "agent", "agent", plain),
        (model, "model", "model", plain),
    ]
);
crate::protojson::impl_de_msg!(
    deny_unknown: true,
    MessageFinished,
    fields: [
        (message, "message", "message", plain),
        (finish, "finish", "finish", enum(crate::v2::FinishReason)),
        (usage, "usage", "usage", opt_plain),
        (cause, "cause", "cause", enum(crate::v2::FinishCause)),
    ]
);
crate::protojson::impl_de_msg!(
    deny_unknown: true,
    PartStarted,
    fields: [
        (message, "message", "message", plain),
        (part, "part", "part", plain),
        (kind, "kind", "kind", plain),
        (tool, "tool", "tool", plain),
        (call_id, "callId", "call_id", plain),
    ]
);
crate::protojson::impl_de_msg!(
    deny_unknown: true,
    PartAppended,
    fields: [
        (message, "message", "message", plain),
        (part, "part", "part", plain),
        (text_delta, "textDelta", "text_delta", plain),
    ]
);
crate::protojson::impl_de_msg!(
    deny_unknown: true,
    PartCompleted,
    fields: [
        (message, "message", "message", plain),
        (part, "part", "part", plain),
    ]
);
crate::protojson::impl_de_msg!(
    deny_unknown: true,
    PartReplaced,
    fields: [
        (message, "message", "message", plain),
        (part, "part", "part", plain),
        (text, "text", "text", plain),
    ]
);
crate::protojson::impl_de_msg!(
    deny_unknown: true,
    ErrorReported,
    fields: [
        (message, "message", "message", plain),
        (code, "code", "code", plain),
        (error_message, "errorMessage", "error_message", plain),
    ]
);
crate::protojson::impl_de_msg!(
    deny_unknown: true,
    ToolStateChanged,
    fields: [
        (message, "message", "message", plain),
        (part, "part", "part", plain),
        (call_id, "callId", "call_id", plain),
        (state, "state", "state", enum(crate::v2::ToolExecutionState)),
        (error_code, "errorCode", "error_code", plain),
        (error_message, "errorMessage", "error_message", plain),
        (input_json, "inputJson", "input_json", plain),
        (output_json, "outputJson", "output_json", plain),
        (duration_ms, "durationMs", "duration_ms", num),
        (tool, "tool", "tool", plain),
    ]
);
crate::protojson::impl_de_msg!(
    deny_unknown: true,
    PermissionRequested,
    fields: [
        (request, "request", "request", plain),
        (interaction, "interaction", "interaction", opt_plain),
    ]
);
crate::protojson::impl_de_msg!(
    deny_unknown: true,
    QuestionRequested,
    fields: [
        (request, "request", "request", plain),
        (interaction, "interaction", "interaction", opt_plain),
    ]
);
crate::protojson::impl_de_msg!(
    deny_unknown: true,
    InteractionResolved,
    fields: [
        (request, "request", "request", plain),
    ]
);
crate::protojson::impl_de_msg!(
    deny_unknown: true,
    TodoUpdated,
    fields: [
        (items, "items", "items", plain),
    ]
);
crate::protojson::impl_de_msg!(
    deny_unknown: true,
    TokensRecorded,
    fields: [
        (message, "message", "message", plain),
        (usage, "usage", "usage", opt_plain),
        (model, "model", "model", plain),
    ]
);
crate::protojson::impl_de_msg!(
    deny_unknown: true,
    CompactionApplied,
    fields: [
        (until_seq, "untilSeq", "until_seq", num),
        (strategy, "strategy", "strategy", plain),
        (message, "message", "message", plain),
        (folded_count, "foldedCount", "folded_count", num),
        (manual, "manual", "manual", plain),
    ]
);
crate::protojson::impl_de_msg!(
    deny_unknown: true,
    SessionGrantChanged,
    fields: [
        (grant, "grant", "grant", opt_plain),
        (change, "change", "change", enum(crate::v2::SessionGrantChange)),
    ]
);
crate::protojson::impl_enum!(LogLevel);
crate::protojson::impl_de_msg!(
    deny_unknown: true,
    IngestLogRequest,
    fields: [
        (service, "service", "service", plain),
        (level, "level", "level", enum(crate::v2::LogLevel)),
        (message, "message", "message", plain),
        (extra, "extra", "extra", opt_plain),
    ]
);
crate::protojson::impl_de_msg!(
    deny_unknown: true,
    IngestLogResponse,
    fields: [
    ]
);
crate::protojson::impl_enum!(McpServerState);
crate::protojson::impl_de_msg!(
    deny_unknown: true,
    McpServerStatus,
    fields: [
        (name, "name", "name", plain),
        (state, "state", "state", enum(crate::v2::McpServerState)),
        (tools, "tools", "tools", plain),
        (error, "error", "error", plain),
        (auth_required, "authRequired", "auth_required", plain),
    ]
);
crate::protojson::impl_de_msg!(
    deny_unknown: true,
    GetMcpStatusRequest,
    fields: [
        (directory, "directory", "directory", plain),
    ]
);
crate::protojson::impl_de_msg!(
    deny_unknown: true,
    GetMcpStatusResponse,
    fields: [
        (servers, "servers", "servers", plain),
    ]
);
crate::protojson::impl_de_msg!(
    deny_unknown: true,
    CommandTransport,
    fields: [
        (command, "command", "command", plain),
        (args, "args", "args", plain),
        (env, "env", "env", plain),
    ]
);
crate::protojson::impl_de_msg!(
    deny_unknown: true,
    UrlTransport,
    fields: [
        (url, "url", "url", plain),
    ]
);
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
crate::protojson::impl_de_msg!(
    deny_unknown: true,
    ConnectMcpRequest,
    fields: [
        (directory, "directory", "directory", plain),
        (name, "name", "name", plain),
    ]
);
crate::protojson::impl_de_msg!(
    deny_unknown: true,
    DisconnectMcpRequest,
    fields: [
        (directory, "directory", "directory", plain),
        (name, "name", "name", plain),
    ]
);
crate::protojson::impl_de_msg!(
    deny_unknown: true,
    StartMcpAuthRequest,
    fields: [
        (directory, "directory", "directory", plain),
        (name, "name", "name", plain),
    ]
);
crate::protojson::impl_de_msg!(
    deny_unknown: true,
    StartMcpAuthResponse,
    fields: [
        (authorization_url, "authorizationUrl", "authorization_url", plain),
    ]
);
crate::protojson::impl_de_msg!(
    deny_unknown: true,
    CompleteMcpAuthRequest,
    fields: [
        (directory, "directory", "directory", plain),
        (name, "name", "name", plain),
        (code, "code", "code", plain),
    ]
);
crate::protojson::impl_de_msg!(
    deny_unknown: true,
    RemoveMcpAuthRequest,
    fields: [
        (directory, "directory", "directory", plain),
        (name, "name", "name", plain),
    ]
);
crate::protojson::impl_de_msg!(
    deny_unknown: true,
    RemoveMcpAuthResponse,
    fields: [
    ]
);
crate::protojson::impl_de_msg!(
    deny_unknown: true,
    SessionMcpPeer,
    fields: [
        (name, "name", "name", plain),
        (socket, "socket", "socket", plain),
        (url, "url", "url", plain),
        (transport, "transport", "transport", plain),
        (headers, "headers", "headers", plain),
    ]
);
crate::protojson::impl_de_msg!(
    deny_unknown: true,
    McpHeader,
    fields: [
        (name, "name", "name", plain),
        (value, "value", "value", plain),
    ]
);
crate::protojson::impl_de_msg!(
    deny_unknown: true,
    OpenMcpSessionRequest,
    fields: [
        (workdir, "workdir", "workdir", plain),
        (model, "model", "model", plain),
        (peers, "peers", "peers", plain),
        (session, "session", "session", plain),
        (ephemeral, "ephemeral", "ephemeral", plain),
        (temp_chat, "tempChat", "temp_chat", plain),
    ]
);
crate::protojson::impl_de_msg!(
    deny_unknown: true,
    OpenMcpSessionResponse,
    fields: [
        (session, "session", "session", plain),
    ]
);
crate::protojson::impl_enum!(VcsFileStatus);
crate::protojson::impl_de_msg!(
    deny_unknown: true,
    ProjectInfo,
    fields: [
        (id, "id", "id", plain),
        (name, "name", "name", plain),
        (roots, "roots", "roots", plain),
        (created_at, "createdAt", "created_at", opt_plain),
        (updated_at, "updatedAt", "updated_at", opt_plain),
        (session_count, "sessionCount", "session_count", num),
        (busy, "busy", "busy", plain),
    ]
);
crate::protojson::impl_de_msg!(
    deny_unknown: true,
    ListProjectsRequest,
    fields: [
        (page, "page", "page", opt_plain),
    ]
);
crate::protojson::impl_de_msg!(
    deny_unknown: true,
    ListProjectsResponse,
    fields: [
        (projects, "projects", "projects", plain),
        (page, "page", "page", opt_plain),
    ]
);
crate::protojson::impl_de_msg!(
    deny_unknown: true,
    GetCurrentProjectRequest,
    fields: [
        (directory, "directory", "directory", plain),
    ]
);
crate::protojson::impl_de_msg!(
    deny_unknown: true,
    ResolveProjectRequest,
    fields: [
        (path, "path", "path", plain),
    ]
);
crate::protojson::impl_de_msg!(
    deny_unknown: true,
    ResolveProjectResponse,
    fields: [
        (project, "project", "project", opt_plain),
    ]
);
crate::protojson::impl_de_msg!(
    deny_unknown: true,
    EnsureProjectForPathRequest,
    fields: [
        (path, "path", "path", plain),
    ]
);
crate::protojson::impl_de_msg!(
    deny_unknown: true,
    EnsureProjectForPathResponse,
    fields: [
        (project, "project", "project", opt_plain),
        (created, "created", "created", plain),
    ]
);
crate::protojson::impl_de_msg!(
    deny_unknown: true,
    CreateProjectRequest,
    fields: [
        (name, "name", "name", plain),
        (roots, "roots", "roots", plain),
    ]
);
crate::protojson::impl_de_msg!(
    deny_unknown: true,
    GetProjectRequest,
    fields: [
        (project, "project", "project", plain),
    ]
);
crate::protojson::impl_de_msg!(
    deny_unknown: true,
    UpdateProjectRequest,
    fields: [
        (project, "project", "project", plain),
        (name, "name", "name", opt_plain),
        (roots, "roots", "roots", plain),
    ]
);
crate::protojson::impl_de_msg!(
    deny_unknown: true,
    DeleteProjectRequest,
    fields: [
        (project, "project", "project", plain),
    ]
);
crate::protojson::impl_de_msg!(
    deny_unknown: true,
    DeleteProjectResponse,
    fields: [
    ]
);
crate::protojson::impl_de_msg!(
    deny_unknown: true,
    ListProjectDirectoriesRequest,
    fields: [
        (project, "project", "project", plain),
    ]
);
crate::protojson::impl_de_msg!(
    deny_unknown: true,
    ListProjectDirectoriesResponse,
    fields: [
        (directories, "directories", "directories", plain),
    ]
);
crate::protojson::impl_de_msg!(
    deny_unknown: true,
    InitProjectGitRequest,
    fields: [
        (project, "project", "project", plain),
    ]
);
crate::protojson::impl_de_msg!(
    deny_unknown: true,
    InitProjectGitResponse,
    fields: [
        (initialized, "initialized", "initialized", plain),
    ]
);
crate::protojson::impl_de_msg!(
    deny_unknown: true,
    GetVcsStatusRequest,
    fields: [
        (directory, "directory", "directory", plain),
    ]
);
crate::protojson::impl_de_msg!(
    deny_unknown: true,
    VcsStatus,
    fields: [
        (branch, "branch", "branch", plain),
        (head, "head", "head", plain),
        (dirty, "dirty", "dirty", num),
        (ahead, "ahead", "ahead", num),
        (behind, "behind", "behind", num),
        (files, "files", "files", plain),
    ]
);
crate::protojson::impl_de_msg!(
    deny_unknown: true,
    VcsFileChange,
    fields: [
        (path, "path", "path", plain),
        (status, "status", "status", enum(crate::v2::VcsFileStatus)),
    ]
);
crate::protojson::impl_de_msg!(
    deny_unknown: true,
    GetVcsDiffRequest,
    fields: [
        (directory, "directory", "directory", plain),
        (raw, "raw", "raw", plain),
        (paths, "paths", "paths", plain),
    ]
);
crate::protojson::impl_de_msg!(
    deny_unknown: true,
    GetVcsDiffResponse,
    fields: [
        (diff, "diff", "diff", plain),
    ]
);
crate::protojson::impl_de_msg!(
    deny_unknown: true,
    ApplyPatchRequest,
    fields: [
        (directory, "directory", "directory", plain),
        (patch, "patch", "patch", plain),
    ]
);
crate::protojson::impl_de_msg!(
    deny_unknown: true,
    ApplyPatchResponse,
    fields: [
        (applied, "applied", "applied", plain),
        (summary, "summary", "summary", plain),
    ]
);
crate::protojson::impl_de_msg!(
    deny_unknown: true,
    GetProjectTrustRequest,
    fields: [
        (path, "path", "path", plain),
    ]
);
crate::protojson::impl_de_msg!(
    deny_unknown: true,
    GetProjectTrustResponse,
    fields: [
        (canonical_path, "canonicalPath", "canonical_path", plain),
        (trust, "trust", "trust", plain),
        (detected_artifacts, "detectedArtifacts", "detected_artifacts", plain),
    ]
);
crate::protojson::impl_de_msg!(
    deny_unknown: true,
    SetProjectTrustRequest,
    fields: [
        (path, "path", "path", plain),
        (trust, "trust", "trust", plain),
    ]
);
crate::protojson::impl_de_msg!(
    deny_unknown: true,
    SetProjectTrustResponse,
    fields: [
        (canonical_path, "canonicalPath", "canonical_path", plain),
        (trust, "trust", "trust", plain),
    ]
);
crate::protojson::impl_enum!(EffortSource);
crate::protojson::impl_enum!(SessionKind);
crate::protojson::impl_de_msg!(
    deny_unknown: true,
    SessionRef,
    fields: [
        (session, "session", "session", plain),
    ]
);
crate::protojson::impl_de_msg!(
    deny_unknown: true,
    SessionInfo,
    fields: [
        (id, "id", "id", plain),
        (parent, "parent", "parent", plain),
        (title, "title", "title", plain),
        (agent, "agent", "agent", plain),
        (model, "model", "model", opt_plain),
        (workdir, "workdir", "workdir", plain),
        (background, "background", "background", plain),
        (time_created, "timeCreated", "time_created", opt_plain),
        (time_updated, "timeUpdated", "time_updated", opt_plain),
        (last_seq, "lastSeq", "last_seq", num),
        (busy, "busy", "busy", plain),
        (permission_mode, "permissionMode", "permission_mode", plain),
        (extensions, "extensions", "extensions", opt_plain),
        (usage, "usage", "usage", opt_plain),
        (forked_from, "forkedFrom", "forked_from", opt_plain),
        (revert, "revert", "revert", opt_plain),
        (archived, "archived", "archived", plain),
        (archived_at, "archivedAt", "archived_at", opt_plain),
        (ephemeral, "ephemeral", "ephemeral", plain),
        (project_id, "projectId", "project_id", plain),
        (kind, "kind", "kind", enum(crate::v2::SessionKind)),
        (effective_effort, "effectiveEffort", "effective_effort", plain),
        (effort_source, "effortSource", "effort_source", enum(crate::v2::EffortSource)),
        (temp_chat, "tempChat", "temp_chat", plain),
        (bundles_outdated, "bundlesOutdated", "bundles_outdated", plain),
    ]
);
crate::protojson::impl_de_msg!(
    deny_unknown: true,
    ForkSource,
    fields: [
        (session, "session", "session", plain),
        (message_id, "messageId", "message_id", plain),
    ]
);
crate::protojson::impl_de_msg!(
    deny_unknown: true,
    SessionRevert,
    fields: [
        (message_id, "messageId", "message_id", plain),
        (text, "text", "text", plain),
        (hidden_messages, "hiddenMessages", "hidden_messages", num),
        (files, "files", "files", plain),
    ]
);
crate::protojson::impl_de_msg!(
    deny_unknown: true,
    CreateSessionRequest,
    fields: [
        (agent, "agent", "agent", plain),
        (model, "model", "model", plain),
        (workdir, "workdir", "workdir", opt_plain),
        (parent, "parent", "parent", plain),
        (initialize, "initialize", "initialize", plain),
        (title, "title", "title", plain),
        (ephemeral, "ephemeral", "ephemeral", plain),
        (project_id, "projectId", "project_id", plain),
        (kind, "kind", "kind", enum(crate::v2::SessionKind)),
        (temp_chat, "tempChat", "temp_chat", plain),
    ]
);
crate::protojson::impl_de_msg!(
    deny_unknown: true,
    CreateSessionResponse,
    fields: [
        (session, "session", "session", opt_plain),
    ]
);
crate::protojson::impl_de_msg!(
    deny_unknown: true,
    GetSessionRequest,
    fields: [
        (session, "session", "session", plain),
    ]
);
crate::protojson::impl_de_msg!(
    deny_unknown: true,
    ListSessionsRequest,
    fields: [
        (parent, "parent", "parent", plain),
        (page, "page", "page", opt_plain),
        (include_archived, "includeArchived", "include_archived", plain),
        (archived_only, "archivedOnly", "archived_only", plain),
        (project_id, "projectId", "project_id", plain),
    ]
);
crate::protojson::impl_de_msg!(
    deny_unknown: true,
    ListSessionsResponse,
    fields: [
        (sessions, "sessions", "sessions", plain),
        (page, "page", "page", opt_plain),
    ]
);
crate::protojson::impl_de_msg!(
    deny_unknown: true,
    UpdateSessionRequest,
    fields: [
        (session, "session", "session", plain),
        (title, "title", "title", opt_plain),
        (model, "model", "model", opt_plain),
        (agent, "agent", "agent", opt_plain),
        (background, "background", "background", opt_plain),
        (permission_mode, "permissionMode", "permission_mode", opt_plain),
        (archived, "archived", "archived", opt_plain),
    ]
);
crate::protojson::impl_de_msg!(
    deny_unknown: true,
    DeleteSessionRequest,
    fields: [
        (session, "session", "session", plain),
    ]
);
crate::protojson::impl_de_msg!(
    deny_unknown: true,
    DeleteSessionResponse,
    fields: [
    ]
);
crate::protojson::impl_de_msg!(
    deny_unknown: true,
    ForkSessionRequest,
    fields: [
        (session, "session", "session", plain),
        (until_seq, "untilSeq", "until_seq", num),
        (message_id, "messageId", "message_id", plain),
    ]
);
crate::protojson::impl_de_msg!(
    deny_unknown: true,
    ForkSessionResponse,
    fields: [
        (session, "session", "session", opt_plain),
        (prompt_text, "promptText", "prompt_text", plain),
    ]
);
crate::protojson::impl_de_msg!(
    deny_unknown: true,
    CompactSessionRequest,
    fields: [
        (session, "session", "session", plain),
        (until_seq, "untilSeq", "until_seq", num),
    ]
);
crate::protojson::impl_de_msg!(
    deny_unknown: true,
    CompactSessionResponse,
    fields: [
        (compacted_until_seq, "compactedUntilSeq", "compacted_until_seq", num),
        (strategy, "strategy", "strategy", plain),
    ]
);
crate::protojson::impl_de_msg!(
    deny_unknown: true,
    SummarizeSessionRequest,
    fields: [
        (session, "session", "session", plain),
    ]
);
crate::protojson::impl_de_msg!(
    deny_unknown: true,
    SummarizeSessionResponse,
    fields: [
        (summary_message, "summaryMessage", "summary_message", plain),
    ]
);
crate::protojson::impl_de_msg!(
    deny_unknown: true,
    RefreshSessionContextRequest,
    fields: [
        (session, "session", "session", plain),
    ]
);
crate::protojson::impl_de_msg!(
    deny_unknown: true,
    RefreshSessionContextResponse,
    fields: [
        (pending, "pending", "pending", plain),
    ]
);
crate::protojson::impl_de_msg!(
    deny_unknown: true,
    RevertSessionRequest,
    fields: [
        (session, "session", "session", plain),
        (until_seq, "untilSeq", "until_seq", num),
        (undo, "undo", "undo", plain),
        (message_id, "messageId", "message_id", plain),
    ]
);
crate::protojson::impl_de_msg!(
    deny_unknown: true,
    RevertSessionResponse,
    fields: [
        (session, "session", "session", opt_plain),
        (files, "files", "files", plain),
    ]
);
crate::protojson::impl_de_msg!(
    deny_unknown: true,
    GetHealthRequest,
    fields: [
    ]
);
crate::protojson::impl_de_msg!(
    deny_unknown: true,
    GetHealthResponse,
    fields: [
        (ok, "ok", "ok", plain),
        (version, "version", "version", plain),
    ]
);
crate::protojson::impl_de_msg!(
    deny_unknown: true,
    GetLocationRequest,
    fields: [
        (directory, "directory", "directory", plain),
    ]
);
crate::protojson::impl_de_msg!(
    deny_unknown: true,
    LocationInfo,
    fields: [
        (directory, "directory", "directory", plain),
        (hostname, "hostname", "hostname", plain),
        (pid, "pid", "pid", num),
        (version, "version", "version", plain),
    ]
);
crate::protojson::impl_de_msg!(
    deny_unknown: true,
    GetConfigRequest,
    fields: [
        (directory, "directory", "directory", plain),
    ]
);
crate::protojson::impl_de_msg!(
    deny_unknown: true,
    GetConfigResponse,
    fields: [
        (values, "values", "values", opt_plain),
    ]
);
crate::protojson::impl_de_msg!(
    deny_unknown: true,
    UpdateConfigRequest,
    fields: [
        (directory, "directory", "directory", plain),
        (patch, "patch", "patch", opt_plain),
    ]
);
crate::protojson::impl_de_msg!(
    deny_unknown: true,
    GetBootstrapRequest,
    fields: [
        (directory, "directory", "directory", plain),
    ]
);
crate::protojson::impl_de_msg!(
    deny_unknown: true,
    Bootstrap,
    fields: [
        (location, "location", "location", opt_plain),
        (config, "config", "config", opt_plain),
        (agents, "agents", "agents", plain),
        (models, "models", "models", plain),
        (providers, "providers", "providers", plain),
        (commands, "commands", "commands", plain),
        (skills, "skills", "skills", plain),
        (tools, "tools", "tools", plain),
        (interactions, "interactions", "interactions", plain),
        (saved_rules, "savedRules", "saved_rules", plain),
        (sessions_cursor, "sessionsCursor", "sessions_cursor", plain),
        (context_files, "contextFiles", "context_files", plain),
    ]
);
crate::protojson::impl_de_msg!(
    deny_unknown: true,
    ContextFile,
    fields: [
        (path, "path", "path", plain),
        (scope, "scope", "scope", plain),
        (bytes, "bytes", "bytes", num),
    ]
);
crate::protojson::impl_de_msg!(
    deny_unknown: true,
    HydrateTuiRequest,
    fields: [
        (directory, "directory", "directory", plain),
        (remote, "remote", "remote", plain),
        (session, "session", "session", plain),
        (resume_session, "resumeSession", "resume_session", plain),
        (resume_picker, "resumePicker", "resume_picker", plain),
        (continue_session, "continueSession", "continue_session", plain),
        (tail_messages, "tailMessages", "tail_messages", num),
        (known_extensions, "knownExtensions", "known_extensions", plain),
        (ensure_project, "ensureProject", "ensure_project", plain),
        (create_ephemeral_if_none, "createEphemeralIfNone", "create_ephemeral_if_none", plain),
        (unarchive_initial, "unarchiveInitial", "unarchive_initial", plain),
    ]
);
crate::protojson::impl_de_msg!(
    deny_unknown: true,
    HydrateTuiResponse,
    fields: [
        (location, "location", "location", opt_plain),
        (trusted, "trusted", "trusted", plain),
        (active_project, "activeProject", "active_project", opt_plain),
        (project_created, "projectCreated", "project_created", plain),
        (trust, "trust", "trust", plain),
        (bootstrap, "bootstrap", "bootstrap", opt_plain),
        (projects, "projects", "projects", plain),
        (protocols, "protocols", "protocols", plain),
        (permission_modes, "permissionModes", "permission_modes", plain),
        (command_diagnostics, "commandDiagnostics", "command_diagnostics", plain),
        (skill_diagnostics, "skillDiagnostics", "skill_diagnostics", plain),
        (sessions, "sessions", "sessions", plain),
        (initial_session, "initialSession", "initial_session", opt_plain),
        (initial_session_created, "initialSessionCreated", "initial_session_created", plain),
        (initial_session_resumed, "initialSessionResumed", "initial_session_resumed", plain),
        (initial_session_missing, "initialSessionMissing", "initial_session_missing", plain),
        (initial_messages, "initialMessages", "initial_messages", plain),
        (has_older_messages, "hasOlderMessages", "has_older_messages", plain),
        (older_messages_cursor, "olderMessagesCursor", "older_messages_cursor", plain),
        (initial_todos, "initialTodos", "initial_todos", opt_plain),
        (tui_extensions, "tuiExtensions", "tui_extensions", plain),
        (bundles, "bundles", "bundles", plain),
    ]
);
crate::protojson::impl_de_msg!(
    deny_unknown: true,
    PtySession,
    fields: [
        (id, "id", "id", plain),
        (shell, "shell", "shell", plain),
        (cols, "cols", "cols", num),
        (rows, "rows", "rows", num),
        (cwd, "cwd", "cwd", plain),
    ]
);
crate::protojson::impl_de_msg!(
    deny_unknown: true,
    ListShellsRequest,
    fields: [
    ]
);
crate::protojson::impl_de_msg!(
    deny_unknown: true,
    ListShellsResponse,
    fields: [
        (shells, "shells", "shells", plain),
    ]
);
crate::protojson::impl_de_msg!(
    deny_unknown: true,
    CreatePtyRequest,
    fields: [
        (directory, "directory", "directory", plain),
        (shell, "shell", "shell", plain),
        (cols, "cols", "cols", num),
        (rows, "rows", "rows", num),
        (cwd, "cwd", "cwd", plain),
        (env, "env", "env", plain),
    ]
);
crate::protojson::impl_de_msg!(
    deny_unknown: true,
    GetPtyRequest,
    fields: [
        (id, "id", "id", plain),
    ]
);
crate::protojson::impl_de_msg!(
    deny_unknown: true,
    UpdatePtyRequest,
    fields: [
        (id, "id", "id", plain),
        (cols, "cols", "cols", opt_num),
        (rows, "rows", "rows", opt_num),
    ]
);
crate::protojson::impl_de_msg!(
    deny_unknown: true,
    DeletePtyRequest,
    fields: [
        (id, "id", "id", plain),
    ]
);
crate::protojson::impl_de_msg!(
    deny_unknown: true,
    DeletePtyResponse,
    fields: [
    ]
);
crate::protojson::impl_de_msg!(
    deny_unknown: true,
    CreateConnectTokenRequest,
    fields: [
        (id, "id", "id", plain),
    ]
);
crate::protojson::impl_de_msg!(
    deny_unknown: true,
    CreateConnectTokenResponse,
    fields: [
        (token, "token", "token", plain),
        (url, "url", "url", plain),
    ]
);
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
crate::protojson::impl_de_msg!(
    deny_unknown: true,
    PtyUpload,
    fields: [
        (id, "id", "id", plain),
        (name, "name", "name", plain),
        (mime, "mime", "mime", plain),
        (data, "data", "data", bytes),
    ]
);
crate::protojson::impl_de_msg!(
    deny_unknown: true,
    PtyUploaded,
    fields: [
        (id, "id", "id", plain),
        (path, "path", "path", plain),
    ]
);
crate::protojson::impl_de_msg!(
    deny_unknown: true,
    PtyUploadFailed,
    fields: [
        (id, "id", "id", plain),
        (reason, "reason", "reason", plain),
    ]
);
crate::protojson::impl_de_msg!(
    deny_unknown: true,
    PtyAttach,
    fields: [
        (id, "id", "id", plain),
        (token, "token", "token", plain),
    ]
);
crate::protojson::impl_de_msg!(
    deny_unknown: true,
    PtyResize,
    fields: [
        (cols, "cols", "cols", num),
        (rows, "rows", "rows", num),
    ]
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
crate::protojson::impl_de_msg!(
    deny_unknown: true,
    ConnectRelayRequest,
    fields: [
        (proxy_url, "proxyUrl", "proxy_url", plain),
        (transport, "transport", "transport", plain),
        (extra_ca_path, "extraCaPath", "extra_ca_path", plain),
        (ephemeral, "ephemeral", "ephemeral", plain),
    ]
);
crate::protojson::impl_de_msg!(
    deny_unknown: true,
    ConnectRelayResponse,
    fields: [
        (status, "status", "status", opt_plain),
        (link, "link", "link", plain),
    ]
);
crate::protojson::impl_de_msg!(
    deny_unknown: true,
    DisconnectRelayRequest,
    fields: [
    ]
);
crate::protojson::impl_de_msg!(
    deny_unknown: true,
    GetRelayStatusRequest,
    fields: [
    ]
);
crate::protojson::impl_de_msg!(
    deny_unknown: true,
    GetRelayLinkRequest,
    fields: [
    ]
);
crate::protojson::impl_de_msg!(
    deny_unknown: true,
    RotateRelayKeyRequest,
    fields: [
    ]
);
crate::protojson::impl_de_msg!(
    deny_unknown: true,
    RelayStatus,
    fields: [
        (state, "state", "state", enum(crate::v2::RelayState)),
        (proxy, "proxy", "proxy", plain),
        (room_id, "roomId", "room_id", plain),
        (redacted_link, "redactedLink", "redacted_link", plain),
        (transport, "transport", "transport", plain),
        (binding, "binding", "binding", plain),
        (binding_reason, "bindingReason", "binding_reason", plain),
        (last_error, "lastError", "last_error", plain),
        (connected_since, "connectedSince", "connected_since", opt_plain),
        (active_streams, "activeStreams", "active_streams", num),
        (ephemeral, "ephemeral", "ephemeral", plain),
    ]
);
crate::protojson::impl_de_msg!(
    deny_unknown: true,
    RelayLinkResponse,
    fields: [
        (link, "link", "link", plain),
        (status, "status", "status", opt_plain),
    ]
);
crate::protojson::impl_enum!(TurnState);
crate::protojson::impl_de_msg!(
    deny_unknown: true,
    PromptTurn,
    fields: [
        (text, "text", "text", plain),
        (attachments, "attachments", "attachments", plain),
    ]
);
crate::protojson::impl_de_msg!(
    deny_unknown: true,
    PromptAttachment,
    fields: [
        (name, "name", "name", plain),
        (mime, "mime", "mime", plain),
        (data, "data", "data", bytes),
        (path, "path", "path", plain),
    ]
);
crate::protojson::impl_de_msg!(
    deny_unknown: true,
    CommandTurn,
    fields: [
        (command, "command", "command", plain),
        (arguments, "arguments", "arguments", plain),
        (text, "text", "text", plain),
        (model, "model", "model", plain),
    ]
);
crate::protojson::impl_de_msg!(
    deny_unknown: true,
    ShellTurn,
    fields: [
        (command, "command", "command", plain),
        (agent, "agent", "agent", plain),
        (model, "model", "model", opt_plain),
    ]
);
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
crate::protojson::impl_de_msg!(
    deny_unknown: true,
    CreateTurnResponse,
    fields: [
        (turn, "turn", "turn", opt_plain),
    ]
);
crate::protojson::impl_de_msg!(
    deny_unknown: true,
    TurnInfo,
    fields: [
        (id, "id", "id", plain),
        (session, "session", "session", plain),
        (state, "state", "state", enum(crate::v2::TurnState)),
        (finish, "finish", "finish", enum(crate::v2::FinishReason)),
        (error_code, "errorCode", "error_code", plain),
        (error_message, "errorMessage", "error_message", plain),
    ]
);
crate::protojson::impl_de_msg!(
    deny_unknown: true,
    GetTurnRequest,
    fields: [
        (session, "session", "session", plain),
        (turn, "turn", "turn", plain),
    ]
);
crate::protojson::impl_de_msg!(
    deny_unknown: true,
    WaitTurnRequest,
    fields: [
        (session, "session", "session", plain),
        (turn, "turn", "turn", plain),
        (timeout_ms, "timeoutMs", "timeout_ms", num),
    ]
);
crate::protojson::impl_de_msg!(
    deny_unknown: true,
    CancelTurnRequest,
    fields: [
        (only_if_current, "onlyIfCurrent", "only_if_current", plain),
        (session, "session", "session", plain),
        (turn, "turn", "turn", plain),
    ]
);
