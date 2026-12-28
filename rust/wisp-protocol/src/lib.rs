//! Validated Serde models for Wisp's current live JSONL-RPC protocol.
//!
//! Python models and the committed JSON Schemas are the semantic source of
//! truth. Wire projections are generated into `OUT_DIR` at compile time from
//! the canonical schemas; public wrappers enforce strict duplicate-key
//! rejection, serde field constraints, and cross-field invariants on
//! deserialization while exposing borrowed read-only wire views via `payload()`.

#![forbid(unsafe_code)]

mod context;
mod discovery;
mod strict_de;
mod validate;

use serde_json::Value;
use std::fmt;

/// The canonical manifest embedded alongside the generated live RPC models.
pub const LIVE_RPC_MANIFEST_JSON: &str = include_str!("../../../schemas/live-rpc/manifest.json");
/// The fixed maximum payload size for either handshake frame.
pub const HANDSHAKE_FRAME_BYTES: usize = 64 * 1024;
/// The schema-level ceiling for negotiated application frames.
pub const MAX_APPLICATION_FRAME_BYTES: usize = 64 * 1024 * 1024;
/// Capability indicating the frontend opens OAuth/login URLs itself instead of backend `webbrowser.open`.
pub const CAPABILITY_CLIENT_OPENS_URLS: &str = "client_opens_urls";
/// Capability indicating the frontend consumes TUI-specific settings such as `tui_keybindings`.
pub const CAPABILITY_TUI_SETTINGS: &str = "tui_settings";
/// Capabilities supported by the current backend release.
pub const SUPPORTED_CAPABILITIES: &[&str] =
    &[CAPABILITY_CLIENT_OPENS_URLS, CAPABILITY_TUI_SETTINGS];

#[derive(Debug)]
pub struct ProtocolDecodeError(String);

impl fmt::Display for ProtocolDecodeError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.0)
    }
}

impl std::error::Error for ProtocolDecodeError {}

fn deserialize_tagged_value<T>(
    value: Value,
    decode: impl FnOnce(&str, strict_de::UniqueKeyDeserializer<Value>) -> Result<T, serde_json::Error>,
    validate: impl FnOnce(&T) -> Result<(), ProtocolDecodeError>,
) -> Result<T, ProtocolDecodeError> {
    let tag = value
        .get("type")
        .and_then(Value::as_str)
        .ok_or_else(|| ProtocolDecodeError("RPC value has no string discriminator".into()))?
        .to_owned();
    let typed = decode(&tag, strict_de::UniqueKeyDeserializer::new(value))
        .map_err(|error| ProtocolDecodeError(format!("invalid RPC value: {error}")))?;
    validate(&typed)?;
    Ok(typed)
}

macro_rules! validated_wire_wrapper {
    (@common $wrapper:ident, $inner:ty) => {
        #[derive(Clone, serde::Serialize)]
        #[serde(transparent)]
        pub struct $wrapper($inner);

        impl std::fmt::Debug for $wrapper {
            fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                let mut value = serde_json::to_value(self).map_err(|_| std::fmt::Error)?;
                match value["type"].as_str() {
                    Some("store_api_key") => {
                        value["api_key"] = serde_json::Value::String("<redacted>".into());
                    }
                    Some("add_mcp_server") => {
                        for field in ["env", "headers"] {
                            if let Some(secrets) = value[field].as_object_mut() {
                                for secret in secrets.values_mut() {
                                    *secret = serde_json::Value::String("<redacted>".into());
                                }
                            }
                        }
                    }
                    Some("preview_mcp_snippet") => {
                        value["snippet"] = serde_json::Value::String("<redacted>".into());
                    }
                    Some("add_plugin_marketplace") => {
                        value["source"] = serde_json::Value::String("<redacted>".into());
                    }
                    _ => {}
                }
                formatter
                    .debug_tuple(stringify!($wrapper))
                    .field(&value)
                    .finish()
            }
        }

        impl $wrapper {
            /// Serialize this validated protocol value for transport or inspection.
            pub fn to_value(&self) -> Result<serde_json::Value, serde_json::Error> {
                serde_json::to_value(self)
            }

            /// Consume this validated protocol value and return its JSON representation.
            pub fn into_value(self) -> Result<serde_json::Value, serde_json::Error> {
                serde_json::to_value(self)
            }
        }

        impl TryFrom<serde_json::Value> for $wrapper {
            type Error = $crate::ProtocolDecodeError;

            fn try_from(value: serde_json::Value) -> Result<Self, Self::Error> {
                deserialize(value)
            }
        }
    };
    (tagged $wrapper:ident, $inner:ty, $dispatch:path, $validate:path) => {
        validated_wire_wrapper!(@common $wrapper, $inner);

        impl<'de> serde::Deserialize<'de> for $wrapper {
            fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
            where
                D: serde::Deserializer<'de>,
            {
                struct TaggedHandler;

                impl<'de> $crate::strict_de::TaggedDeserializer<'de> for TaggedHandler {
                    type Output = $inner;

                    fn deserialize_with_tag<D2>(
                        self,
                        tag: &str,
                        deserializer: D2,
                    ) -> Result<Self::Output, D2::Error>
                    where
                        D2: serde::Deserializer<'de>,
                    {
                        $dispatch(tag, deserializer)
                    }
                }

                let inner = $crate::strict_de::deserialize_tagged_object(deserializer, TaggedHandler)?;
                $validate(&inner).map_err(serde::de::Error::custom)?;
                Ok(Self(inner))
            }
        }
    };
    (struct $wrapper:ident, $inner:ty, $validate:path) => {
        validated_wire_wrapper!(@common $wrapper, $inner);

        impl<'de> serde::Deserialize<'de> for $wrapper {
            fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
            where
                D: serde::Deserializer<'de>,
            {
                let inner: $inner = $crate::strict_de::deserialize_unique_keys(deserializer)?;
                $validate(&inner).map_err(serde::de::Error::custom)?;
                Ok(Self(inner))
            }
        }
    };
}

pub mod handshake_request {
    #[allow(clippy::all, dead_code, unused_imports)]
    pub(crate) mod generated {
        include!(concat!(env!("OUT_DIR"), "/handshake_request.rs"));
    }

    validated_wire_wrapper!(
        struct RpcHandshakeRequest,
        generated::RpcHandshakeRequest,
        super::validate::validate_handshake_request
    );

    impl RpcHandshakeRequest {
        /// Construct a handshake request offering and requiring explicit capabilities.
        pub fn with_capabilities(
            frontend_name: &str,
            frontend_version: &str,
            supported_capabilities: &[&str],
            required_capabilities: &[&str],
        ) -> Result<Self, super::ProtocolDecodeError> {
            let frontend_name = frontend_name.parse().map_err(|error| {
                super::ProtocolDecodeError(format!("invalid RPC value: {error}"))
            })?;
            let frontend_version = frontend_version.parse().map_err(|error| {
                super::ProtocolDecodeError(format!("invalid RPC value: {error}"))
            })?;
            let parse_capabilities = |values: &[&str]| -> Result<
                Vec<generated::RpcCapability>,
                super::ProtocolDecodeError,
            > {
                let mut parsed = Vec::with_capacity(values.len());
                for value in values {
                    let capability: generated::RpcCapability = value.parse().map_err(|error| {
                        super::ProtocolDecodeError(format!("invalid RPC value: {error}"))
                    })?;
                    parsed.push(capability);
                }
                parsed.sort_by(|left, right| left.as_str().cmp(right.as_str()));
                Ok(parsed)
            };
            let request = generated::RpcHandshakeRequest {
                frontend_name,
                frontend_version,
                required_capabilities: parse_capabilities(required_capabilities)?,
                supported_capabilities: parse_capabilities(supported_capabilities)?,
                type_: "rpc.handshake.request".to_owned(),
            };
            super::validate::validate_handshake_request(&request)?;
            Ok(Self(request))
        }

        /// Construct the frontend's current, capability-free live RPC request.
        pub fn current(
            frontend_name: &str,
            frontend_version: &str,
        ) -> Result<Self, super::ProtocolDecodeError> {
            Self::with_capabilities(frontend_name, frontend_version, &[], &[])
        }

        pub(crate) fn inner(&self) -> &generated::RpcHandshakeRequest {
            &self.0
        }
    }

    pub fn deserialize(
        value: serde_json::Value,
    ) -> Result<RpcHandshakeRequest, super::ProtocolDecodeError> {
        let request: generated::RpcHandshakeRequest =
            super::strict_de::deserialize_unique_keys(value).map_err(|error| {
                super::ProtocolDecodeError(format!("invalid RPC value: {error}"))
            })?;
        super::validate::validate_handshake_request(&request)?;
        Ok(RpcHandshakeRequest(request))
    }
}

pub mod handshake_response {
    #[allow(clippy::all, dead_code, unused_imports)]
    pub(crate) mod generated {
        include!(concat!(env!("OUT_DIR"), "/handshake_response.rs"));
    }

    validated_wire_wrapper!(
        tagged RpcHandshakeResponse,
        generated::RpcHandshakeResponse,
        generated::deserialize_by_type,
        super::validate::validate_handshake_response
    );

    impl RpcHandshakeResponse {
        /// Return the backend package version reported by either outcome.
        pub fn backend_package_version(&self) -> String {
            match &self.0 {
                generated::RpcHandshakeResponse::Accepted(accepted) => {
                    accepted.backend_package_version.to_string()
                }
                generated::RpcHandshakeResponse::Rejected(rejected) => {
                    rejected.backend_package_version.to_string()
                }
            }
        }

        /// Return the backend's safe rejection code and message, if rejected.
        pub fn rejection(&self) -> Option<(String, String)> {
            match &self.0 {
                generated::RpcHandshakeResponse::Rejected(rejected) => {
                    Some((rejected.code.to_string(), rejected.message.to_string()))
                }
                generated::RpcHandshakeResponse::Accepted(_) => None,
            }
        }

        /// Return the directional frame limits on acceptance.
        pub fn accepted_contract(&self) -> Option<(usize, usize)> {
            match &self.0 {
                generated::RpcHandshakeResponse::Accepted(accepted) => Some((
                    accepted.limits.max_client_frame_bytes.get() as usize,
                    accepted.limits.max_server_frame_bytes.get() as usize,
                )),
                generated::RpcHandshakeResponse::Rejected(_) => None,
            }
        }

        /// Return the capabilities negotiated on acceptance.
        pub fn negotiated_capabilities(&self) -> Option<Vec<String>> {
            match &self.0 {
                generated::RpcHandshakeResponse::Accepted(accepted) => Some(
                    accepted
                        .capabilities
                        .iter()
                        .map(|capability| capability.to_string())
                        .collect(),
                ),
                generated::RpcHandshakeResponse::Rejected(_) => None,
            }
        }

        /// Verify that an accepted response does not violate ``request``'s capability offer.
        pub fn validate_against(
            &self,
            request: &super::handshake_request::RpcHandshakeRequest,
        ) -> Result<(), super::ProtocolDecodeError> {
            let generated::RpcHandshakeResponse::Accepted(accepted) = &self.0 else {
                return Ok(());
            };
            let offered = &request.inner().supported_capabilities;
            let required = &request.inner().required_capabilities;
            if !accepted.capabilities.iter().all(|capability| {
                offered
                    .iter()
                    .any(|item| item.as_str() == capability.as_str())
            }) {
                return Err(super::ProtocolDecodeError(
                    "backend selected a capability the frontend did not offer".into(),
                ));
            }
            if !required.iter().all(|req| {
                accepted
                    .capabilities
                    .iter()
                    .any(|selected| selected.as_str() == req.as_str())
            }) {
                return Err(super::ProtocolDecodeError(
                    "backend omitted a required frontend capability".into(),
                ));
            }
            Ok(())
        }
    }

    pub fn deserialize(
        value: serde_json::Value,
    ) -> Result<RpcHandshakeResponse, super::ProtocolDecodeError> {
        super::deserialize_tagged_value(
            value,
            generated::deserialize_by_type,
            super::validate::validate_handshake_response,
        )
        .map(RpcHandshakeResponse)
    }
}

pub mod commands {
    #[allow(clippy::all, dead_code, unused_imports)]
    pub(crate) mod generated {
        include!(concat!(env!("OUT_DIR"), "/commands.rs"));
    }

    validated_wire_wrapper!(
        tagged WispTypedClientRpcCommands,
        generated::WispTypedClientRpcCommands,
        generated::deserialize_by_type,
        super::validate::validate_command
    );

    pub use generated::SessionTreeView;

    /// Use the full get_messages allowance for older pages during hydration.
    /// The initial preview and interactive paging keep their smaller requests.
    pub const HISTORY_MESSAGE_LIMIT: usize = 500;

    #[derive(Clone, Copy, Debug, serde::Serialize, serde::Deserialize, Eq, PartialEq)]
    #[serde(rename_all = "snake_case")]
    pub enum PermissionMode {
        Ask,
        Auto,
        AutoCommands,
        Yolo,
    }

    impl PermissionMode {
        const fn into_wire(self) -> generated::PermissionMode {
            match self {
                Self::Ask => generated::PermissionMode::Ask,
                Self::Auto => generated::PermissionMode::Auto,
                Self::AutoCommands => generated::PermissionMode::AutoCommands,
                Self::Yolo => generated::PermissionMode::Yolo,
            }
        }
    }

    /// When a run offers the codemode tool: when a script may call one of its MCP tools,
    /// or always, or never.
    #[derive(Clone, Copy, Debug, serde::Serialize, serde::Deserialize, Eq, PartialEq)]
    #[serde(rename_all = "snake_case")]
    pub enum CodemodeSetting {
        Automatic,
        Always,
        Never,
    }

    impl CodemodeSetting {
        const fn into_wire(self) -> generated::CodemodeSetting {
            match self {
                Self::Automatic => generated::CodemodeSetting::Automatic,
                Self::Always => generated::CodemodeSetting::Always,
                Self::Never => generated::CodemodeSetting::Never,
            }
        }
    }

    /// Which tools the model sees when codemode is offered.
    #[derive(Clone, Copy, Debug, Default, serde::Serialize, serde::Deserialize, Eq, PartialEq)]
    #[serde(rename_all = "snake_case")]
    pub enum CodemodePresentation {
        #[default]
        DirectAndCodemode,
        CodemodeOnly,
    }

    impl CodemodePresentation {
        const fn into_wire(self) -> generated::CodemodePresentation {
            match self {
                Self::DirectAndCodemode => generated::CodemodePresentation::DirectAndCodemode,
                Self::CodemodeOnly => generated::CodemodePresentation::CodemodeOnly,
            }
        }
    }

    /// Terminal image protocol preference persisted in user settings.
    #[derive(Clone, Copy, Debug, Default, serde::Serialize, serde::Deserialize, Eq, PartialEq)]
    #[serde(rename_all = "kebab-case")]
    pub enum TuiImageProtocol {
        #[default]
        Auto,
        KittyUnicode,
        Kitty,
        Iterm2,
        Sixel,
        Halfblock,
    }

    impl TuiImageProtocol {
        const fn into_wire(self) -> generated::TuiImageProtocol {
            match self {
                Self::Auto => generated::TuiImageProtocol::Auto,
                Self::KittyUnicode => generated::TuiImageProtocol::KittyUnicode,
                Self::Kitty => generated::TuiImageProtocol::Kitty,
                Self::Iterm2 => generated::TuiImageProtocol::Iterm2,
                Self::Sixel => generated::TuiImageProtocol::Sixel,
                Self::Halfblock => generated::TuiImageProtocol::Halfblock,
            }
        }
    }

    /// MCP tool exposure mode persisted in user settings.
    #[derive(Clone, Copy, Debug, Default, serde::Serialize, serde::Deserialize, Eq, PartialEq)]
    #[serde(rename_all = "snake_case")]
    pub enum McpToolExposure {
        #[default]
        Auto,
        Direct,
        OnDemand,
    }

    impl McpToolExposure {
        const fn into_wire(self) -> generated::McpToolExposure {
            match self {
                Self::Auto => generated::McpToolExposure::Auto,
                Self::Direct => generated::McpToolExposure::Direct,
                Self::OnDemand => generated::McpToolExposure::OnDemand,
            }
        }
    }

    /// Safe editable user-level setting keys accepted by `update_settings`.
    #[derive(Clone, Copy, Debug, serde::Serialize, serde::Deserialize, Eq, PartialEq)]
    #[serde(rename_all = "snake_case")]
    pub enum UserSettingKey {
        Provider,
        Model,
        Effort,
        ProtectedPaths,
        Retry,
        CodexReadTimeoutSeconds,
        ContextReserveTokens,
        AutoCompactionEnabled,
        AutoSessionTitle,
        WebSearch,
        WakeOnProcessExit,
        Codemode,
        CodemodePresentation,
        Subagents,
        SubagentModel,
        McpToolExposure,
        OpenaiCompatible,
        TuiImages,
        TuiKeybindings,
    }

    impl UserSettingKey {
        const fn into_wire(self) -> generated::UserSettingKey {
            match self {
                Self::Provider => generated::UserSettingKey::Provider,
                Self::Model => generated::UserSettingKey::Model,
                Self::Effort => generated::UserSettingKey::Effort,
                Self::ProtectedPaths => generated::UserSettingKey::ProtectedPaths,
                Self::Retry => generated::UserSettingKey::Retry,
                Self::CodexReadTimeoutSeconds => generated::UserSettingKey::CodexReadTimeoutSeconds,
                Self::ContextReserveTokens => generated::UserSettingKey::ContextReserveTokens,
                Self::AutoCompactionEnabled => generated::UserSettingKey::AutoCompactionEnabled,
                Self::AutoSessionTitle => generated::UserSettingKey::AutoSessionTitle,
                Self::WebSearch => generated::UserSettingKey::WebSearch,
                Self::WakeOnProcessExit => generated::UserSettingKey::WakeOnProcessExit,
                Self::Codemode => generated::UserSettingKey::Codemode,
                Self::CodemodePresentation => generated::UserSettingKey::CodemodePresentation,
                Self::Subagents => generated::UserSettingKey::Subagents,
                Self::SubagentModel => generated::UserSettingKey::SubagentModel,
                Self::McpToolExposure => generated::UserSettingKey::McpToolExposure,
                Self::OpenaiCompatible => generated::UserSettingKey::OpenaiCompatible,
                Self::TuiImages => generated::UserSettingKey::TuiImages,
                Self::TuiKeybindings => generated::UserSettingKey::TuiKeybindings,
            }
        }
    }

    /// Partial retry settings update payload for `update_settings`.
    #[derive(Clone, Debug, Default, PartialEq)]
    pub struct RetrySettingsInput {
        pub max_retries: Option<i64>,
        pub base_delay_seconds: Option<f64>,
        pub max_delay_seconds: Option<f64>,
    }

    /// OpenAI-compatible endpoint settings payload for `update_settings`.
    #[derive(Clone, Debug, Eq, PartialEq)]
    pub struct OpenAICompatibleSettingsInput {
        pub provider_name: String,
        pub base_url: String,
        pub default_model: String,
        pub requires_api_key: bool,
        pub ca_bundle: Option<String>,
    }

    impl Default for OpenAICompatibleSettingsInput {
        fn default() -> Self {
            Self {
                provider_name: "openai-compatible".to_owned(),
                base_url: String::new(),
                default_model: String::new(),
                requires_api_key: true,
                ca_bundle: None,
            }
        }
    }

    /// Partial user settings mutation payload for `update_settings`.
    #[derive(Clone, Debug, Default, PartialEq)]
    pub struct UserSettingsUpdate {
        pub provider: Option<String>,
        pub model: Option<String>,
        pub effort: Option<String>,
        pub protected_paths: Option<Vec<String>>,
        pub retry: Option<RetrySettingsInput>,
        pub codex_read_timeout_seconds: Option<f64>,
        pub context_reserve_tokens: Option<u64>,
        pub auto_compaction_enabled: Option<bool>,
        pub auto_session_title: Option<bool>,
        pub web_search: Option<bool>,
        pub wake_on_process_exit: Option<bool>,
        pub codemode: Option<bool>,
        pub codemode_presentation: Option<CodemodePresentation>,
        pub subagents: Option<bool>,
        pub subagent_model: Option<String>,
        pub mcp_tool_exposure: Option<McpToolExposure>,
        pub openai_compatible: Option<OpenAICompatibleSettingsInput>,
        pub tui_images: Option<TuiImageProtocol>,
        pub tui_keybindings: Option<std::collections::HashMap<String, Vec<String>>>,
        pub clear: Vec<UserSettingKey>,
    }

    /// Lifetime granted by an approved tool request.
    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    pub enum ApprovalScope {
        Once,
        ToolSession,
        AllSession,
        AllProject,
        CommandPrefixProject,
    }

    /// Backend execution mode, shared by command builders and frontend state.
    #[derive(Clone, Copy, Debug, Default, serde::Serialize, serde::Deserialize, Eq, PartialEq)]
    #[serde(rename_all = "lowercase")]
    pub enum AgentMode {
        #[default]
        Build,
        Plan,
    }

    impl AgentMode {
        pub const fn as_str(self) -> &'static str {
            match self {
                Self::Build => "build",
                Self::Plan => "plan",
            }
        }

        const fn into_wire(self) -> generated::AgentMode {
            match self {
                Self::Build => generated::AgentMode::Build,
                Self::Plan => generated::AgentMode::Plan,
            }
        }
    }

    /// Explicit model configuration; omitted fields retain the backend's semantics.
    #[derive(Clone, Debug, Default, Eq, PartialEq, serde::Serialize)]
    pub struct ModelConfiguration {
        #[serde(skip_serializing_if = "Option::is_none")]
        pub provider: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        pub model: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        pub effort: Option<String>,
        pub clear_effort: bool,
        pub persist_model_selection: bool,
    }

    /// One active agent queue addressed by the live RPC protocol.
    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    pub enum QueueKind {
        Steering,
        FollowUp,
    }

    /// Backend-owned drain policy for one queue.
    #[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
    pub enum QueueMode {
        #[default]
        OneAtATime,
        All,
    }

    impl QueueMode {
        pub const fn as_wire_value(self) -> &'static str {
            match self {
                Self::OneAtATime => "one_at_a_time",
                Self::All => "all",
            }
        }

        const fn into_wire(self) -> generated::SetQueueModeCommandMode {
            match self {
                Self::OneAtATime => generated::SetQueueModeCommandMode::OneAtATime,
                Self::All => generated::SetQueueModeCommandMode::All,
            }
        }
    }

    impl QueueKind {
        /// Return the canonical live-RPC wire value.
        pub const fn as_wire_value(self) -> &'static str {
            match self {
                Self::Steering => "steering",
                Self::FollowUp => "follow_up",
            }
        }

        const fn into_pop_wire(self) -> generated::PopQueueCommandKind {
            match self {
                Self::Steering => generated::PopQueueCommandKind::Steering,
                Self::FollowUp => generated::PopQueueCommandKind::FollowUp,
            }
        }

        const fn into_set_mode_wire(self) -> generated::SetQueueModeCommandKind {
            match self {
                Self::Steering => generated::SetQueueModeCommandKind::Steering,
                Self::FollowUp => generated::SetQueueModeCommandKind::FollowUp,
            }
        }

        const fn into_clear_wire(self) -> generated::ClearQueueCommandKind {
            match self {
                Self::Steering => generated::ClearQueueCommandKind::Steering,
                Self::FollowUp => generated::ClearQueueCommandKind::FollowUp,
            }
        }
    }

    impl ApprovalScope {
        const fn into_wire(self) -> generated::ApprovalScope {
            match self {
                Self::Once => generated::ApprovalScope::Once,
                Self::ToolSession => generated::ApprovalScope::ToolSession,
                Self::AllSession => generated::ApprovalScope::AllSession,
                Self::AllProject => generated::ApprovalScope::AllProject,
                Self::CommandPrefixProject => generated::ApprovalScope::CommandPrefixProject,
            }
        }
    }

    fn parse_field<T>(value: &str) -> Result<T, super::ProtocolDecodeError>
    where
        T: std::str::FromStr,
        T::Err: std::fmt::Display,
    {
        value
            .parse::<T>()
            .map_err(|error| super::ProtocolDecodeError(format!("invalid RPC value: {error}")))
    }

    fn parse_images<T>(images: &[serde_json::Value]) -> Result<Vec<T>, super::ProtocolDecodeError>
    where
        T: serde::de::DeserializeOwned,
    {
        if images.is_empty() {
            return Ok(Vec::new());
        }
        images
            .iter()
            .map(|image| {
                serde_json::from_value(image.clone()).map_err(|error| {
                    super::ProtocolDecodeError(format!("invalid RPC value: {error}"))
                })
            })
            .collect()
    }

    fn mcp_launch_to_wire(
        launch: &crate::discovery::McpServerLaunch,
    ) -> Result<generated::RpcMcpServerLaunch, super::ProtocolDecodeError> {
        let headers_from = launch
            .headers_from
            .iter()
            .map(|header| {
                Ok(generated::RpcMcpHeaderFrom {
                    header: parse_field(&header.header)?,
                    scheme: header.scheme.clone(),
                    variable: parse_field(&header.variable)?,
                })
            })
            .collect::<Result<Vec<_>, super::ProtocolDecodeError>>()?;
        Ok(generated::RpcMcpServerLaunch {
            args: launch.args.clone(),
            command: launch.command.clone(),
            env_from: launch.env_from.clone(),
            env_names: launch.env_names.clone(),
            header_names: launch.header_names.clone(),
            headers_from,
            url: launch.url.clone(),
        })
    }

    fn build_command(
        command: generated::WispTypedClientRpcCommands,
    ) -> Result<WispTypedClientRpcCommands, super::ProtocolDecodeError> {
        super::validate::validate_command(&command)?;
        Ok(WispTypedClientRpcCommands(command))
    }

    impl WispTypedClientRpcCommands {
        pub fn permissions(
            id: &str,
            mode: Option<PermissionMode>,
        ) -> Result<Self, super::ProtocolDecodeError> {
            match mode {
                Some(mode) => build_command(
                    generated::WispTypedClientRpcCommands::SetPermissionsCommand(
                        generated::SetPermissionsCommand {
                            id: Some(parse_field(id)?),
                            mode: mode.into_wire(),
                            type_: "set_permissions".to_owned(),
                        },
                    ),
                ),
                None => build_command(
                    generated::WispTypedClientRpcCommands::GetPermissionsCommand(
                        generated::GetPermissionsCommand {
                            id: Some(parse_field(id)?),
                            type_: "get_permissions".to_owned(),
                        },
                    ),
                ),
            }
        }

        /// Remove one saved per-project command-prefix allow rule.
        pub fn revoke_command_rule(
            id: &str,
            prefix: &str,
        ) -> Result<Self, super::ProtocolDecodeError> {
            build_command(
                generated::WispTypedClientRpcCommands::RevokeCommandRuleCommand(
                    generated::RevokeCommandRuleCommand {
                        id: Some(parse_field(id)?),
                        prefix: parse_field(prefix)?,
                        type_: "revoke_command_rule".to_owned(),
                    },
                ),
            )
        }

        /// Read the codemode setting, or apply and save a new one.
        pub fn codemode(
            id: &str,
            setting: Option<CodemodeSetting>,
        ) -> Result<Self, super::ProtocolDecodeError> {
            match setting {
                Some(setting) => {
                    build_command(generated::WispTypedClientRpcCommands::SetCodemodeCommand(
                        generated::SetCodemodeCommand {
                            id: Some(parse_field(id)?),
                            presentation: None,
                            setting: setting.into_wire(),
                            type_: "set_codemode".to_owned(),
                        },
                    ))
                }
                None => build_command(generated::WispTypedClientRpcCommands::GetCodemodeCommand(
                    generated::GetCodemodeCommand {
                        id: Some(parse_field(id)?),
                        type_: "get_codemode".to_owned(),
                    },
                )),
            }
        }

        /// Save a presentation while preserving the current availability setting.
        pub fn codemode_presentation(
            id: &str,
            setting: CodemodeSetting,
            presentation: CodemodePresentation,
        ) -> Result<Self, super::ProtocolDecodeError> {
            build_command(generated::WispTypedClientRpcCommands::SetCodemodeCommand(
                generated::SetCodemodeCommand {
                    id: Some(parse_field(id)?),
                    presentation: Some(presentation.into_wire()),
                    setting: setting.into_wire(),
                    type_: "set_codemode".to_owned(),
                },
            ))
        }

        /// Read the subagents setting, or turn subagents on or off and save that.
        pub fn subagents(
            id: &str,
            enabled: Option<bool>,
        ) -> Result<Self, super::ProtocolDecodeError> {
            match enabled {
                Some(enabled) => {
                    build_command(generated::WispTypedClientRpcCommands::SetSubagentsCommand(
                        generated::SetSubagentsCommand {
                            enabled,
                            id: Some(parse_field(id)?),
                            type_: "set_subagents".to_owned(),
                        },
                    ))
                }
                None => build_command(generated::WispTypedClientRpcCommands::GetSubagentsCommand(
                    generated::GetSubagentsCommand {
                        id: Some(parse_field(id)?),
                        type_: "get_subagents".to_owned(),
                    },
                )),
            }
        }

        /// Choose the model fresh subagents use and save it; None clears the choice.
        pub fn subagent_model(
            id: &str,
            model: Option<&str>,
        ) -> Result<Self, super::ProtocolDecodeError> {
            build_command(
                generated::WispTypedClientRpcCommands::SetSubagentModelCommand(
                    generated::SetSubagentModelCommand {
                        id: Some(parse_field(id)?),
                        model: model.map(parse_field).transpose()?,
                        type_: "set_subagent_model".to_owned(),
                    },
                ),
            )
        }

        /// Change only the current process's execution mode.
        pub fn configure_mode(
            id: &str,
            mode: AgentMode,
        ) -> Result<Self, super::ProtocolDecodeError> {
            build_command(generated::WispTypedClientRpcCommands::ConfigureCommand(
                generated::ConfigureCommand {
                    auto_compaction_enabled: None,
                    clear_effort: false,
                    effort: None,
                    id: Some(parse_field(id)?),
                    mode: Some(mode.into_wire()),
                    model: None,
                    persist_model_selection: false,
                    provider: None,
                    type_: "configure".to_owned(),
                    web_search: None,
                },
            ))
        }

        /// Discover the backend's frontend-neutral command metadata.
        pub fn get_commands(id: &str) -> Result<Self, super::ProtocolDecodeError> {
            build_command(generated::WispTypedClientRpcCommands::GetCommandsCommand(
                generated::GetCommandsCommand {
                    id: Some(parse_field(id)?),
                    type_: "get_commands".to_owned(),
                },
            ))
        }

        /// Request a bounded snapshot using backend-owned traversal and policy.
        pub fn get_git_diff(id: &str) -> Result<Self, super::ProtocolDecodeError> {
            build_command(generated::WispTypedClientRpcCommands::GetGitDiffCommand(
                generated::GetGitDiffCommand {
                    id: Some(parse_field(id)?),
                    type_: "get_git_diff".to_owned(),
                },
            ))
        }

        pub fn get_project_files(id: &str) -> Result<Self, super::ProtocolDecodeError> {
            build_command(
                generated::WispTypedClientRpcCommands::GetProjectFilesCommand(
                    generated::GetProjectFilesCommand {
                        directory: None,
                        id: Some(parse_field(id)?),
                        progressive: None,
                        type_: "get_project_files".to_owned(),
                    },
                ),
            )
        }

        /// List immediate children of a project-relative directory. An empty path lists the root.
        pub fn get_project_directory(
            id: &str,
            directory: &str,
        ) -> Result<Self, super::ProtocolDecodeError> {
            build_command(
                generated::WispTypedClientRpcCommands::GetProjectFilesCommand(
                    generated::GetProjectFilesCommand {
                        directory: Some(parse_field(directory)?),
                        id: Some(parse_field(id)?),
                        progressive: None,
                        type_: "get_project_files".to_owned(),
                    },
                ),
            )
        }

        /// Request project-wide matches with bounded intermediate reports.
        pub fn get_project_file_index(id: &str) -> Result<Self, super::ProtocolDecodeError> {
            build_command(
                generated::WispTypedClientRpcCommands::GetProjectFilesCommand(
                    generated::GetProjectFilesCommand {
                        directory: None,
                        id: Some(parse_field(id)?),
                        progressive: Some(true),
                        type_: "get_project_files".to_owned(),
                    },
                ),
            )
        }

        /// Reload supported file settings only when the backend is idle.
        pub fn reload(id: &str) -> Result<Self, super::ProtocolDecodeError> {
            build_command(generated::WispTypedClientRpcCommands::ReloadCommand(
                generated::ReloadCommand {
                    id: Some(parse_field(id)?),
                    type_: "reload".to_owned(),
                },
            ))
        }

        /// Read current runtime state without becoming the active command.
        pub fn get_state(id: &str) -> Result<Self, super::ProtocolDecodeError> {
            build_command(generated::WispTypedClientRpcCommands::GetStateCommand(
                generated::GetStateCommand {
                    id: Some(parse_field(id)?),
                    type_: "get_state".to_owned(),
                },
            ))
        }

        /// Validate a model selection against the canonical configure contract.
        pub fn configure_model(
            id: &str,
            configuration: &ModelConfiguration,
        ) -> Result<Self, super::ProtocolDecodeError> {
            build_command(generated::WispTypedClientRpcCommands::ConfigureCommand(
                generated::ConfigureCommand {
                    auto_compaction_enabled: None,
                    clear_effort: configuration.clear_effort,
                    effort: configuration
                        .effort
                        .as_deref()
                        .map(parse_field)
                        .transpose()?,
                    id: Some(parse_field(id)?),
                    mode: None,
                    model: configuration
                        .model
                        .as_deref()
                        .map(parse_field)
                        .transpose()?,
                    persist_model_selection: configuration.persist_model_selection,
                    provider: configuration
                        .provider
                        .as_deref()
                        .map(parse_field)
                        .transpose()?,
                    type_: "configure".to_owned(),
                    web_search: None,
                },
            ))
        }

        /// Request the backend-authoritative provider and model catalog.
        pub fn get_model_catalog(id: &str) -> Result<Self, super::ProtocolDecodeError> {
            build_command(
                generated::WispTypedClientRpcCommands::GetModelCatalogCommand(
                    generated::GetModelCatalogCommand {
                        id: Some(parse_field(id)?),
                        type_: "get_model_catalog".to_owned(),
                    },
                ),
            )
        }

        /// Request the sanitized provider connection catalog.
        pub fn get_connection_catalog(id: &str) -> Result<Self, super::ProtocolDecodeError> {
            build_command(
                generated::WispTypedClientRpcCommands::GetConnectionCatalogCommand(
                    generated::GetConnectionCatalogCommand {
                        id: Some(parse_field(id)?),
                        type_: "get_connection_catalog".to_owned(),
                    },
                ),
            )
        }

        /// Persist one provider API key through the secret-bearing command path.
        pub fn store_api_key(
            id: &str,
            provider: &str,
            api_key: &str,
        ) -> Result<Self, super::ProtocolDecodeError> {
            build_command(generated::WispTypedClientRpcCommands::StoreApiKeyCommand(
                generated::StoreApiKeyCommand {
                    api_key: parse_field(api_key)?,
                    id: Some(parse_field(id)?),
                    provider: parse_field(provider)?,
                    type_: "store_api_key".to_owned(),
                },
            ))
        }

        /// Remove stored credentials for one provider.
        pub fn disconnect_provider(
            id: &str,
            provider: &str,
        ) -> Result<Self, super::ProtocolDecodeError> {
            build_command(
                generated::WispTypedClientRpcCommands::DisconnectProviderCommand(
                    generated::DisconnectProviderCommand {
                        id: Some(parse_field(id)?),
                        provider: parse_field(provider)?,
                        type_: "disconnect_provider".to_owned(),
                    },
                ),
            )
        }

        /// Start a backend-owned device-code connection flow.
        pub fn begin_device_code(
            id: &str,
            provider: &str,
        ) -> Result<Self, super::ProtocolDecodeError> {
            build_command(
                generated::WispTypedClientRpcCommands::BeginDeviceCodeCommand(
                    generated::BeginDeviceCodeCommand {
                        id: Some(parse_field(id)?),
                        provider: parse_field(provider)?,
                        type_: "begin_device_code".to_owned(),
                    },
                ),
            )
        }

        /// Construct one agent-turn request.
        pub fn prompt(id: &str, prompt: &str) -> Result<Self, super::ProtocolDecodeError> {
            Self::prompt_with_images(id, prompt, &[])
        }

        /// Construct one agent-turn request with images attached.
        pub fn prompt_with_images(
            id: &str,
            prompt: &str,
            images: &[serde_json::Value],
        ) -> Result<Self, super::ProtocolDecodeError> {
            Self::prompt_with_attachments(id, prompt, images, None)
        }

        /// Construct one agent-turn request with optional images and a saved session.
        pub fn prompt_with_attachments(
            id: &str,
            prompt: &str,
            images: &[serde_json::Value],
            saved_session_id: Option<&str>,
        ) -> Result<Self, super::ProtocolDecodeError> {
            build_command(generated::WispTypedClientRpcCommands::PromptCommand(
                generated::PromptCommand {
                    id: Some(parse_field(id)?),
                    images: parse_images(images)?,
                    prompt: prompt.to_owned(),
                    saved_session_id: saved_session_id.map(parse_field).transpose()?,
                    type_: "prompt".to_owned(),
                },
            ))
        }

        /// Initialize project guidance through the backend-owned workflow.
        pub fn init(id: &str) -> Result<Self, super::ProtocolDecodeError> {
            build_command(generated::WispTypedClientRpcCommands::InitCommand(
                generated::InitCommand {
                    id: Some(parse_field(id)?),
                    type_: "init".to_owned(),
                },
            ))
        }

        /// Queue text after the active run's current assistant/tool batch.
        pub fn steer(id: &str, content: &str) -> Result<Self, super::ProtocolDecodeError> {
            Self::steer_with_images(id, content, &[])
        }

        /// Queue a steering message with base64-encoded image files attached.
        pub fn steer_with_images(
            id: &str,
            content: &str,
            images: &[serde_json::Value],
        ) -> Result<Self, super::ProtocolDecodeError> {
            build_command(generated::WispTypedClientRpcCommands::SteerCommand(
                generated::SteerCommand {
                    content: content.to_owned(),
                    id: Some(parse_field(id)?),
                    images: parse_images(images)?,
                    type_: "steer".to_owned(),
                },
            ))
        }

        /// Queue text for when the active run would otherwise stop.
        pub fn follow_up(id: &str, content: &str) -> Result<Self, super::ProtocolDecodeError> {
            Self::follow_up_with_images(id, content, &[])
        }

        /// Queue a follow-up message with base64-encoded image files attached.
        pub fn follow_up_with_images(
            id: &str,
            content: &str,
            images: &[serde_json::Value],
        ) -> Result<Self, super::ProtocolDecodeError> {
            build_command(generated::WispTypedClientRpcCommands::FollowUpCommand(
                generated::FollowUpCommand {
                    content: content.to_owned(),
                    id: Some(parse_field(id)?),
                    images: parse_images(images)?,
                    type_: "follow_up".to_owned(),
                },
            ))
        }

        /// Construct a response to one pending tool approval request.
        pub fn approval(
            id: &str,
            call_id: &str,
            approved: bool,
            reason: Option<&str>,
            scope: Option<ApprovalScope>,
        ) -> Result<Self, super::ProtocolDecodeError> {
            build_command(generated::WispTypedClientRpcCommands::ApprovalCommand(
                generated::ApprovalCommand {
                    approved,
                    call_id: parse_field(call_id)?,
                    id: Some(parse_field(id)?),
                    reason: reason.map(str::to_owned),
                    scope: scope.map(ApprovalScope::into_wire),
                    type_: "approval".to_owned(),
                },
            ))
        }

        /// Construct a request for the active session's usage snapshot.
        pub fn get_session_stats(id: &str) -> Result<Self, super::ProtocolDecodeError> {
            build_command(
                generated::WispTypedClientRpcCommands::GetSessionStatsCommand(
                    generated::GetSessionStatsCommand {
                        id: Some(parse_field(id)?),
                        type_: "get_session_stats".to_owned(),
                    },
                ),
            )
        }

        /// Inspect the active skill catalog without performing discovery.
        pub fn get_skills(id: &str) -> Result<Self, super::ProtocolDecodeError> {
            build_command(generated::WispTypedClientRpcCommands::GetSkillsCommand(
                generated::GetSkillsCommand {
                    id: Some(parse_field(id)?),
                    type_: "get_skills".to_owned(),
                },
            ))
        }

        /// Inspect registered plugin marketplaces and installed plugins.
        pub fn get_plugins(id: &str) -> Result<Self, super::ProtocolDecodeError> {
            build_command(generated::WispTypedClientRpcCommands::GetPluginsCommand(
                generated::GetPluginsCommand {
                    id: Some(parse_field(id)?),
                    type_: "get_plugins".to_owned(),
                },
            ))
        }

        /// Fetch and register a plugin marketplace.
        pub fn add_plugin_marketplace(
            id: &str,
            source: &str,
            name: Option<&str>,
            git_ref: Option<&str>,
        ) -> Result<Self, super::ProtocolDecodeError> {
            build_command(
                generated::WispTypedClientRpcCommands::AddPluginMarketplaceCommand(
                    generated::AddPluginMarketplaceCommand {
                        id: Some(parse_field(id)?),
                        name: name.map(parse_field).transpose()?,
                        ref_: git_ref.map(parse_field).transpose()?,
                        source: parse_field(source)?,
                        type_: "add_plugin_marketplace".to_owned(),
                    },
                ),
            )
        }

        /// Remove a registered plugin marketplace.
        pub fn remove_plugin_marketplace(
            id: &str,
            name: &str,
            force: bool,
        ) -> Result<Self, super::ProtocolDecodeError> {
            build_command(
                generated::WispTypedClientRpcCommands::RemovePluginMarketplaceCommand(
                    generated::RemovePluginMarketplaceCommand {
                        force,
                        id: Some(parse_field(id)?),
                        name: parse_field(name)?,
                        type_: "remove_plugin_marketplace".to_owned(),
                    },
                ),
            )
        }

        /// Update one or all registered plugin marketplaces.
        pub fn update_plugin_marketplace(
            id: &str,
            name: Option<&str>,
        ) -> Result<Self, super::ProtocolDecodeError> {
            build_command(
                generated::WispTypedClientRpcCommands::UpdatePluginMarketplaceCommand(
                    generated::UpdatePluginMarketplaceCommand {
                        id: Some(parse_field(id)?),
                        name: name.map(parse_field).transpose()?,
                        type_: "update_plugin_marketplace".to_owned(),
                    },
                ),
            )
        }

        /// Install a plugin from a registered marketplace and refresh live skills.
        pub fn install_plugin(id: &str, spec: &str) -> Result<Self, super::ProtocolDecodeError> {
            build_command(generated::WispTypedClientRpcCommands::InstallPluginCommand(
                generated::InstallPluginCommand {
                    id: Some(parse_field(id)?),
                    spec: parse_field(spec)?,
                    type_: "install_plugin".to_owned(),
                },
            ))
        }

        /// Uninstall an installed plugin and refresh live skills.
        pub fn uninstall_plugin(
            id: &str,
            spec: &str,
            purge_data: bool,
        ) -> Result<Self, super::ProtocolDecodeError> {
            build_command(
                generated::WispTypedClientRpcCommands::UninstallPluginCommand(
                    generated::UninstallPluginCommand {
                        id: Some(parse_field(id)?),
                        purge_data,
                        spec: parse_field(spec)?,
                        type_: "uninstall_plugin".to_owned(),
                    },
                ),
            )
        }

        /// Enable or disable an installed plugin and refresh live skills.
        pub fn set_plugin_enabled(
            id: &str,
            spec: &str,
            enabled: bool,
        ) -> Result<Self, super::ProtocolDecodeError> {
            build_command(
                generated::WispTypedClientRpcCommands::SetPluginEnabledCommand(
                    generated::SetPluginEnabledCommand {
                        enabled,
                        id: Some(parse_field(id)?),
                        spec: parse_field(spec)?,
                        type_: "set_plugin_enabled".to_owned(),
                    },
                ),
            )
        }

        /// Update one or all installed plugins and refresh live skills.
        pub fn update_plugin(
            id: &str,
            spec: Option<&str>,
        ) -> Result<Self, super::ProtocolDecodeError> {
            build_command(generated::WispTypedClientRpcCommands::UpdatePluginCommand(
                generated::UpdatePluginCommand {
                    id: Some(parse_field(id)?),
                    spec: spec.map(parse_field).transpose()?,
                    type_: "update_plugin".to_owned(),
                },
            ))
        }

        /// Approve or revoke confirmation for a plugin-bundled MCP server.
        pub fn set_plugin_mcp_server_approved(
            id: &str,
            spec: &str,
            server_name: &str,
            approved: bool,
            expected: Option<&crate::discovery::McpServerLaunch>,
        ) -> Result<Self, super::ProtocolDecodeError> {
            if approved && expected.is_none() {
                return Err(super::ProtocolDecodeError(
                    "approving a plugin MCP server requires the confirmed launch settings".into(),
                ));
            }
            build_command(
                generated::WispTypedClientRpcCommands::SetPluginMcpServerApprovedCommand(
                    generated::SetPluginMcpServerApprovedCommand {
                        approved,
                        expected: expected.map(mcp_launch_to_wire).transpose()?,
                        id: Some(parse_field(id)?),
                        server_name: parse_field(server_name)?,
                        spec: parse_field(spec)?,
                        type_: "set_plugin_mcp_server_approved".to_owned(),
                    },
                ),
            )
        }

        /// Inspect current MCP status without reconnecting servers.
        pub fn get_mcp_status(id: &str) -> Result<Self, super::ProtocolDecodeError> {
            build_command(generated::WispTypedClientRpcCommands::GetMcpStatusCommand(
                generated::GetMcpStatusCommand {
                    id: Some(parse_field(id)?),
                    type_: "get_mcp_status".to_owned(),
                },
            ))
        }

        /// Save an MCP server the user confirmed, then restart MCP servers.
        ///
        /// `launch.env_names` and `launch.header_names` are ignored: `env` and
        /// `headers` carry the literal values the user entered, which travel only
        /// through this secret-bearing command. `launch.headers_from` is sent as saved.
        pub fn add_mcp_server(
            id: &str,
            name: &str,
            launch: &crate::discovery::McpServerLaunch,
            env: &[(String, String)],
            headers: &[(String, String)],
            replace: bool,
        ) -> Result<Self, super::ProtocolDecodeError> {
            build_command(generated::WispTypedClientRpcCommands::AddMcpServerCommand(
                generated::AddMcpServerCommand {
                    args: launch.args.clone(),
                    command: launch.command.as_deref().map(parse_field).transpose()?,
                    env: env.iter().cloned().collect(),
                    env_from: launch.env_from.clone(),
                    headers: headers.iter().cloned().collect(),
                    headers_from: launch
                        .headers_from
                        .iter()
                        .map(|header| (header.header.clone(), header.template()))
                        .collect(),
                    id: Some(parse_field(id)?),
                    name: parse_field(name)?,
                    replace,
                    type_: "add_mcp_server".to_owned(),
                    url: launch.url.as_deref().map(parse_field).transpose()?,
                },
            ))
        }

        /// Remove an MCP server, then restart MCP servers.
        pub fn remove_mcp_server(id: &str, name: &str) -> Result<Self, super::ProtocolDecodeError> {
            build_command(
                generated::WispTypedClientRpcCommands::RemoveMcpServerCommand(
                    generated::RemoveMcpServerCommand {
                        id: Some(parse_field(id)?),
                        name: parse_field(name)?,
                        type_: "remove_mcp_server".to_owned(),
                    },
                ),
            )
        }

        /// Enable or disable an MCP server, then restart MCP servers.
        ///
        /// Enabling requires `expected`: the launch settings the user confirmed.
        pub fn set_mcp_server_enabled(
            id: &str,
            name: &str,
            enabled: bool,
            expected: Option<&crate::discovery::McpServerLaunch>,
        ) -> Result<Self, super::ProtocolDecodeError> {
            if enabled && expected.is_none() {
                return Err(super::ProtocolDecodeError(
                    "enabling an MCP server requires the confirmed launch settings".into(),
                ));
            }
            build_command(
                generated::WispTypedClientRpcCommands::SetMcpServerEnabledCommand(
                    generated::SetMcpServerEnabledCommand {
                        enabled,
                        expected: expected.map(mcp_launch_to_wire).transpose()?,
                        id: Some(parse_field(id)?),
                        name: parse_field(name)?,
                        type_: "set_mcp_server_enabled".to_owned(),
                    },
                ),
            )
        }

        /// Mark tools read-only in an MCP server's settings, then restart MCP servers.
        ///
        /// `tool_names` are the hinted tools the user confirmed.
        pub fn mark_mcp_tools_read_only(
            id: &str,
            name: &str,
            tool_names: &[String],
        ) -> Result<Self, super::ProtocolDecodeError> {
            let parsed_tools = tool_names
                .iter()
                .map(|tool| parse_field(tool))
                .collect::<Result<Vec<_>, _>>()?;
            build_command(
                generated::WispTypedClientRpcCommands::MarkMcpToolsReadOnlyCommand(
                    generated::MarkMcpToolsReadOnlyCommand {
                        id: Some(parse_field(id)?),
                        name: parse_field(name)?,
                        tool_names: parsed_tools,
                        type_: "mark_mcp_tools_read_only".to_owned(),
                    },
                ),
            )
        }

        /// Sign in to an HTTP MCP server with OAuth in the user's browser.
        pub fn login_mcp_server(id: &str, name: &str) -> Result<Self, super::ProtocolDecodeError> {
            build_command(
                generated::WispTypedClientRpcCommands::LoginMcpServerCommand(
                    generated::LoginMcpServerCommand {
                        id: Some(parse_field(id)?),
                        name: parse_field(name)?,
                        type_: "login_mcp_server".to_owned(),
                    },
                ),
            )
        }

        /// Forget an MCP server's OAuth sign-in.
        pub fn logout_mcp_server(id: &str, name: &str) -> Result<Self, super::ProtocolDecodeError> {
            build_command(
                generated::WispTypedClientRpcCommands::LogoutMcpServerCommand(
                    generated::LogoutMcpServerCommand {
                        id: Some(parse_field(id)?),
                        name: parse_field(name)?,
                        type_: "logout_mcp_server".to_owned(),
                    },
                ),
            )
        }

        /// Reload MCP servers from the user settings and restart them.
        pub fn reconnect_mcp(id: &str) -> Result<Self, super::ProtocolDecodeError> {
            build_command(generated::WispTypedClientRpcCommands::ReconnectMcpCommand(
                generated::ReconnectMcpCommand {
                    id: Some(parse_field(id)?),
                    type_: "reconnect_mcp".to_owned(),
                },
            ))
        }

        /// Parse a pasted MCP config snippet without saving it.
        pub fn preview_mcp_snippet(
            id: &str,
            snippet: &str,
        ) -> Result<Self, super::ProtocolDecodeError> {
            build_command(
                generated::WispTypedClientRpcCommands::PreviewMcpSnippetCommand(
                    generated::PreviewMcpSnippetCommand {
                        id: Some(parse_field(id)?),
                        snippet: parse_field(snippet)?,
                        type_: "preview_mcp_snippet".to_owned(),
                    },
                ),
            )
        }

        /// Compact the selected persisted session using optional summary guidance.
        pub fn compact(
            id: &str,
            instructions: Option<&str>,
        ) -> Result<Self, super::ProtocolDecodeError> {
            build_command(generated::WispTypedClientRpcCommands::CompactCommand(
                generated::CompactCommand {
                    id: Some(parse_field(id)?),
                    instructions: instructions.map(str::to_owned),
                    type_: "compact".to_owned(),
                },
            ))
        }

        /// Change provider-native search for the current process only.
        pub fn configure_search(
            id: &str,
            enabled: bool,
        ) -> Result<Self, super::ProtocolDecodeError> {
            build_command(generated::WispTypedClientRpcCommands::ConfigureCommand(
                generated::ConfigureCommand {
                    auto_compaction_enabled: None,
                    clear_effort: false,
                    effort: None,
                    id: Some(parse_field(id)?),
                    mode: None,
                    model: None,
                    persist_model_selection: false,
                    provider: None,
                    type_: "configure".to_owned(),
                    web_search: Some(enabled),
                },
            ))
        }

        /// Change automatic compaction for the current process only.
        pub fn configure_auto_compaction(
            id: &str,
            enabled: bool,
        ) -> Result<Self, super::ProtocolDecodeError> {
            build_command(generated::WispTypedClientRpcCommands::ConfigureCommand(
                generated::ConfigureCommand {
                    auto_compaction_enabled: Some(enabled),
                    clear_effort: false,
                    effort: None,
                    id: Some(parse_field(id)?),
                    mode: None,
                    model: None,
                    persist_model_selection: false,
                    provider: None,
                    type_: "configure".to_owned(),
                    web_search: None,
                },
            ))
        }

        /// Construct a bounded persisted-session catalog request.
        pub fn get_sessions(id: &str) -> Result<Self, super::ProtocolDecodeError> {
            Self::search_sessions(id, "", None)
        }

        pub fn search_sessions(
            id: &str,
            query: &str,
            cursor: Option<&str>,
        ) -> Result<Self, super::ProtocolDecodeError> {
            Self::search_session_catalog(id, query, cursor, false)
        }

        /// Search the saved-session catalog without preparing or repairing its files.
        pub fn search_saved_sessions(
            id: &str,
            query: &str,
            cursor: Option<&str>,
        ) -> Result<Self, super::ProtocolDecodeError> {
            Self::search_session_catalog(id, query, cursor, true)
        }

        fn search_session_catalog(
            id: &str,
            query: &str,
            cursor: Option<&str>,
            read_only: bool,
        ) -> Result<Self, super::ProtocolDecodeError> {
            if query.len() > 1024 {
                return Err(super::ProtocolDecodeError(
                    "Session query exceeds 1024 UTF-8 bytes".into(),
                ));
            }
            build_command(generated::WispTypedClientRpcCommands::GetSessionsCommand(
                generated::GetSessionsCommand {
                    cursor: cursor.map(parse_field).transpose()?,
                    id: Some(parse_field(id)?),
                    limit: 50,
                    query: (!query.is_empty())
                        .then(|| parse_field(query))
                        .transpose()?,
                    read_only: read_only.then_some(true),
                    type_: "get_sessions".to_owned(),
                },
            ))
        }

        /// Construct a request to deselect the active session.
        pub fn new_session(id: &str) -> Result<Self, super::ProtocolDecodeError> {
            build_command(generated::WispTypedClientRpcCommands::NewSessionCommand(
                generated::NewSessionCommand {
                    id: Some(parse_field(id)?),
                    type_: "new_session".to_owned(),
                },
            ))
        }

        /// Construct a request to select one persisted session.
        pub fn select_session(
            id: &str,
            session_id: &str,
        ) -> Result<Self, super::ProtocolDecodeError> {
            build_command(generated::WispTypedClientRpcCommands::SelectSessionCommand(
                generated::SelectSessionCommand {
                    id: Some(parse_field(id)?),
                    session_id: parse_field(session_id)?,
                    type_: "select_session".to_owned(),
                },
            ))
        }

        /// Construct one bounded latest-page history request.
        pub fn get_messages(
            id: &str,
            session_id: Option<&str>,
        ) -> Result<Self, super::ProtocolDecodeError> {
            build_command(generated::WispTypedClientRpcCommands::GetMessagesCommand(
                generated::GetMessagesCommand {
                    after_entry_id: None,
                    allow_during_prompt: None,
                    before_entry_id: None,
                    complete_structure: Some(true),
                    entry_ids: Vec::new(),
                    stream_older: None,
                    full_content: Some(false),
                    id: Some(parse_field(id)?),
                    limit: std::num::NonZeroU64::new(200).expect("non-zero limit"),
                    session_id: session_id.map(parse_field).transpose()?,
                    type_: "get_messages".to_owned(),
                },
            ))
        }

        /// Fetch the bounded projection of a single evicted message.
        pub fn get_message_snapshot(
            id: &str,
            session_id: Option<&str>,
            entry_id: &str,
        ) -> Result<Self, super::ProtocolDecodeError> {
            build_command(generated::WispTypedClientRpcCommands::GetMessagesCommand(
                generated::GetMessagesCommand {
                    after_entry_id: None,
                    allow_during_prompt: None,
                    before_entry_id: None,
                    complete_structure: Some(true),
                    entry_ids: vec![parse_field(entry_id)?],
                    stream_older: None,
                    full_content: Some(false),
                    id: Some(parse_field(id)?),
                    limit: std::num::NonZeroU64::new(1).expect("non-zero limit"),
                    session_id: session_id.map(parse_field).transpose()?,
                    type_: "get_messages".to_owned(),
                },
            ))
        }

        /// Construct one bounded older-page history request.
        pub fn get_messages_older(
            id: &str,
            session_id: Option<&str>,
            before_entry_id: &str,
        ) -> Result<Self, super::ProtocolDecodeError> {
            Self::get_messages_before(id, session_id, before_entry_id, 75, false)
        }

        /// Stream the remaining older pages under a single command ID.
        pub fn get_messages_hydration_older(
            id: &str,
            session_id: Option<&str>,
            before_entry_id: &str,
        ) -> Result<Self, super::ProtocolDecodeError> {
            Self::get_messages_before(
                id,
                session_id,
                before_entry_id,
                HISTORY_MESSAGE_LIMIT as u64,
                true,
            )
        }

        fn get_messages_before(
            id: &str,
            session_id: Option<&str>,
            before_entry_id: &str,
            limit: u64,
            stream_older: bool,
        ) -> Result<Self, super::ProtocolDecodeError> {
            let limit = std::num::NonZeroU64::new(limit).ok_or_else(|| {
                super::ProtocolDecodeError("invalid RPC value: zero limit".into())
            })?;
            build_command(generated::WispTypedClientRpcCommands::GetMessagesCommand(
                generated::GetMessagesCommand {
                    after_entry_id: None,
                    allow_during_prompt: Some(true),
                    before_entry_id: Some(parse_field(before_entry_id)?),
                    complete_structure: Some(true),
                    entry_ids: Vec::new(),
                    stream_older: stream_older.then_some(true),
                    full_content: Some(false),
                    id: Some(parse_field(id)?),
                    limit,
                    session_id: session_id.map(parse_field).transpose()?,
                    type_: "get_messages".to_owned(),
                },
            ))
        }

        /// Construct one bounded newer-page history request.
        pub fn get_messages_newer(
            id: &str,
            session_id: Option<&str>,
            after_entry_id: &str,
        ) -> Result<Self, super::ProtocolDecodeError> {
            build_command(generated::WispTypedClientRpcCommands::GetMessagesCommand(
                generated::GetMessagesCommand {
                    after_entry_id: Some(parse_field(after_entry_id)?),
                    allow_during_prompt: Some(true),
                    before_entry_id: None,
                    complete_structure: Some(true),
                    entry_ids: Vec::new(),
                    stream_older: None,
                    full_content: Some(false),
                    id: Some(parse_field(id)?),
                    limit: std::num::NonZeroU64::new(75).expect("non-zero limit"),
                    session_id: session_id.map(parse_field).transpose()?,
                    type_: "get_messages".to_owned(),
                },
            ))
        }

        /// Construct one exact persisted-message fetch for an on-demand detail view.
        pub fn get_message_detail(
            id: &str,
            session_id: Option<&str>,
            entry_id: &str,
        ) -> Result<Self, super::ProtocolDecodeError> {
            build_command(generated::WispTypedClientRpcCommands::GetMessagesCommand(
                generated::GetMessagesCommand {
                    after_entry_id: None,
                    allow_during_prompt: Some(true),
                    before_entry_id: None,
                    complete_structure: Some(true),
                    entry_ids: vec![parse_field(entry_id)?],
                    stream_older: None,
                    full_content: Some(true),
                    id: Some(parse_field(id)?),
                    limit: std::num::NonZeroU64::new(1).expect("non-zero limit"),
                    session_id: session_id.map(parse_field).transpose()?,
                    type_: "get_messages".to_owned(),
                },
            ))
        }

        /// Set or clear the selected session's display name.
        pub fn set_session_name(id: &str, name: &str) -> Result<Self, super::ProtocolDecodeError> {
            build_command(
                generated::WispTypedClientRpcCommands::SetSessionNameCommand(
                    generated::SetSessionNameCommand {
                        id: Some(parse_field(id)?),
                        name: name.to_owned(),
                        session_id: None,
                        type_: "set_session_name".to_owned(),
                    },
                ),
            )
        }

        /// Delete one inactive saved session and its private scratch folder.
        pub fn delete_session(
            id: &str,
            session_id: &str,
        ) -> Result<Self, super::ProtocolDecodeError> {
            build_command(generated::WispTypedClientRpcCommands::DeleteSessionCommand(
                generated::DeleteSessionCommand {
                    id: Some(parse_field(id)?),
                    session_id: parse_field(session_id)?,
                    type_: "delete_session".to_owned(),
                },
            ))
        }

        /// Move the session's working directory to `path`, entering its project if it
        /// lies outside the current one. The backend resolves `path` against the
        /// current folder and expands `~`.
        pub fn change_directory(id: &str, path: &str) -> Result<Self, super::ProtocolDecodeError> {
            build_command(
                generated::WispTypedClientRpcCommands::ChangeDirectoryCommand(
                    generated::ChangeDirectoryCommand {
                        id: Some(parse_field(id)?),
                        path: parse_field(path)?,
                        type_: "change_directory".to_owned(),
                    },
                ),
            )
        }

        /// Clone the selected session's active path and select the clone.
        pub fn clone_session(id: &str) -> Result<Self, super::ProtocolDecodeError> {
            build_command(generated::WispTypedClientRpcCommands::CloneSessionCommand(
                generated::CloneSessionCommand {
                    id: Some(parse_field(id)?),
                    type_: "clone_session".to_owned(),
                },
            ))
        }

        /// Fork before one persisted user message and select the fork.
        pub fn fork_session(id: &str, entry_id: &str) -> Result<Self, super::ProtocolDecodeError> {
            Self::fork_session_at_leaf(id, entry_id, None)
        }

        /// Reject the fork if the displayed source branch has since advanced.
        pub fn fork_session_at_leaf(
            id: &str,
            entry_id: &str,
            expected_active_leaf_id: Option<&str>,
        ) -> Result<Self, super::ProtocolDecodeError> {
            build_command(generated::WispTypedClientRpcCommands::ForkSessionCommand(
                generated::ForkSessionCommand {
                    entry_id: parse_field(entry_id)?,
                    expected_active_leaf_id: expected_active_leaf_id
                        .map(parse_field)
                        .transpose()?,
                    id: Some(parse_field(id)?),
                    type_: "fork_session".to_owned(),
                },
            ))
        }

        /// Request one bounded append-ordered page of the selected session tree.
        pub fn get_session_tree(
            id: &str,
            after_entry_id: Option<&str>,
        ) -> Result<Self, super::ProtocolDecodeError> {
            Self::session_tree_page(id, after_entry_id, SessionTreeView::Tree)
        }

        /// Request a tree page or the active branch's user prompts, newest first.
        pub fn session_tree_page(
            id: &str,
            after_entry_id: Option<&str>,
            view: SessionTreeView,
        ) -> Result<Self, super::ProtocolDecodeError> {
            build_command(
                generated::WispTypedClientRpcCommands::GetSessionTreeCommand(
                    generated::GetSessionTreeCommand {
                        after_entry_id: after_entry_id.map(parse_field).transpose()?,
                        id: Some(parse_field(id)?),
                        limit: std::num::NonZeroU64::new(200).expect("non-zero limit"),
                        type_: "get_session_tree".to_owned(),
                        view,
                    },
                ),
            )
        }

        /// Navigate the selected session tree to one persisted entry.
        pub fn navigate_session_tree(
            id: &str,
            entry_id: &str,
        ) -> Result<Self, super::ProtocolDecodeError> {
            build_command(
                generated::WispTypedClientRpcCommands::NavigateSessionTreeCommand(
                    generated::NavigateSessionTreeCommand {
                        entry_id: parse_field(entry_id)?,
                        id: Some(parse_field(id)?),
                        type_: "navigate_session_tree".to_owned(),
                    },
                ),
            )
        }

        /// Reverse the selected session's latest explicit tree navigation.
        pub fn unrevert_session_tree(id: &str) -> Result<Self, super::ProtocolDecodeError> {
            build_command(
                generated::WispTypedClientRpcCommands::UnrevertSessionTreeCommand(
                    generated::UnrevertSessionTreeCommand {
                        id: Some(parse_field(id)?),
                        type_: "unrevert_session_tree".to_owned(),
                    },
                ),
            )
        }

        /// Construct a request to cancel a running or queued command.
        pub fn cancel(id: &str, target_id: &str) -> Result<Self, super::ProtocolDecodeError> {
            build_command(generated::WispTypedClientRpcCommands::CancelCommand(
                generated::CancelCommand {
                    id: Some(parse_field(id)?),
                    target_id: parse_field(target_id)?,
                    type_: "cancel".to_owned(),
                },
            ))
        }

        /// Move a running foreground `bash` call to the background, for the user.
        pub fn background_tool_call(
            id: &str,
            call_id: &str,
        ) -> Result<Self, super::ProtocolDecodeError> {
            build_command(
                generated::WispTypedClientRpcCommands::BackgroundToolCallCommand(
                    generated::BackgroundToolCallCommand {
                        call_id: parse_field(call_id)?,
                        id: Some(parse_field(id)?),
                        type_: "background_tool_call".to_owned(),
                    },
                ),
            )
        }

        /// Stop a background process the agent started, on the user's behalf.
        pub fn cancel_process(
            id: &str,
            process_id: &str,
        ) -> Result<Self, super::ProtocolDecodeError> {
            build_command(generated::WispTypedClientRpcCommands::CancelProcessCommand(
                generated::CancelProcessCommand {
                    id: Some(parse_field(id)?),
                    process_id: parse_field(process_id)?,
                    type_: "cancel_process".to_owned(),
                },
            ))
        }

        /// List the session's background processes, running or ended.
        pub fn get_processes(id: &str) -> Result<Self, super::ProtocolDecodeError> {
            build_command(generated::WispTypedClientRpcCommands::GetProcessesCommand(
                generated::GetProcessesCommand {
                    id: Some(parse_field(id)?),
                    type_: "get_processes".to_owned(),
                },
            ))
        }

        /// Read a background process's latest output without draining what the agent
        /// polls.
        pub fn get_process_output(
            id: &str,
            process_id: &str,
        ) -> Result<Self, super::ProtocolDecodeError> {
            build_command(
                generated::WispTypedClientRpcCommands::GetProcessOutputCommand(
                    generated::GetProcessOutputCommand {
                        id: Some(parse_field(id)?),
                        process_id: parse_field(process_id)?,
                        type_: "get_process_output".to_owned(),
                    },
                ),
            )
        }

        /// Request the active or retained queue state.
        pub fn get_queue_state(id: &str) -> Result<Self, super::ProtocolDecodeError> {
            build_command(generated::WispTypedClientRpcCommands::GetQueueStateCommand(
                generated::GetQueueStateCommand {
                    id: Some(parse_field(id)?),
                    type_: "get_queue_state".to_owned(),
                },
            ))
        }

        /// Mutate only the queue snapshot the caller actually displayed.
        pub fn guarded_pop_queue(
            id: &str,
            kind: QueueKind,
            token: &str,
        ) -> Result<Self, super::ProtocolDecodeError> {
            build_command(generated::WispTypedClientRpcCommands::PopQueueCommand(
                generated::PopQueueCommand {
                    expected_token: Some(parse_field(token)?),
                    id: Some(parse_field(id)?),
                    kind: kind.into_pop_wire(),
                    type_: "pop_queue".to_owned(),
                },
            ))
        }

        pub fn set_queue_mode(
            id: &str,
            kind: QueueKind,
            mode: QueueMode,
            token: &str,
        ) -> Result<Self, super::ProtocolDecodeError> {
            build_command(generated::WispTypedClientRpcCommands::SetQueueModeCommand(
                generated::SetQueueModeCommand {
                    expected_token: Some(parse_field(token)?),
                    id: Some(parse_field(id)?),
                    kind: kind.into_set_mode_wire(),
                    mode: mode.into_wire(),
                    type_: "set_queue_mode".to_owned(),
                },
            ))
        }

        pub fn clear_queue(
            id: &str,
            kind: Option<QueueKind>,
            token: &str,
        ) -> Result<Self, super::ProtocolDecodeError> {
            build_command(generated::WispTypedClientRpcCommands::ClearQueueCommand(
                generated::ClearQueueCommand {
                    expected_token: Some(parse_field(token)?),
                    id: Some(parse_field(id)?),
                    kind: kind.map(QueueKind::into_clear_wire),
                    type_: "clear_queue".to_owned(),
                },
            ))
        }

        /// Remove the latest item from one active queue.
        pub fn pop_queue(id: &str, kind: QueueKind) -> Result<Self, super::ProtocolDecodeError> {
            build_command(generated::WispTypedClientRpcCommands::PopQueueCommand(
                generated::PopQueueCommand {
                    expected_token: None,
                    id: Some(parse_field(id)?),
                    kind: kind.into_pop_wire(),
                    type_: "pop_queue".to_owned(),
                },
            ))
        }

        /// Construct a response to one pending project-trust request.
        pub fn trust(
            id: &str,
            request_id: &str,
            trusted: bool,
            reason: Option<&str>,
            transient: Option<bool>,
        ) -> Result<Self, super::ProtocolDecodeError> {
            build_command(generated::WispTypedClientRpcCommands::TrustCommand(
                generated::TrustCommand {
                    id: Some(parse_field(id)?),
                    reason: reason.map(str::to_owned),
                    request_id: parse_field(request_id)?,
                    transient,
                    trusted,
                    type_: "trust".to_owned(),
                },
            ))
        }

        /// Read the active project's effective and saved trust state upfront.
        pub fn get_trust(id: &str) -> Result<Self, super::ProtocolDecodeError> {
            build_command(generated::WispTypedClientRpcCommands::GetTrustCommand(
                generated::GetTrustCommand {
                    id: Some(parse_field(id)?),
                    type_: "get_trust".to_owned(),
                },
            ))
        }

        /// Set the active project's trust state upfront between active runs.
        pub fn set_trust(
            id: &str,
            trusted: bool,
            transient: Option<bool>,
        ) -> Result<Self, super::ProtocolDecodeError> {
            build_command(generated::WispTypedClientRpcCommands::SetTrustCommand(
                generated::SetTrustCommand {
                    id: Some(parse_field(id)?),
                    transient,
                    trusted,
                    type_: "set_trust".to_owned(),
                },
            ))
        }

        /// Forget any persisted trust decision for the active project.
        pub fn forget_trust(id: &str) -> Result<Self, super::ProtocolDecodeError> {
            build_command(generated::WispTypedClientRpcCommands::ForgetTrustCommand(
                generated::ForgetTrustCommand {
                    id: Some(parse_field(id)?),
                    type_: "forget_trust".to_owned(),
                },
            ))
        }

        /// Construct the typed command used to request graceful backend shutdown.
        pub fn shutdown(id: &str) -> Result<Self, super::ProtocolDecodeError> {
            build_command(generated::WispTypedClientRpcCommands::ShutdownCommand(
                generated::ShutdownCommand {
                    id: Some(parse_field(id)?),
                    type_: "shutdown".to_owned(),
                },
            ))
        }

        /// Run one user-initiated `!` shell command without persisting it to model history.
        pub fn run_shell(id: &str, command: &str) -> Result<Self, super::ProtocolDecodeError> {
            build_command(generated::WispTypedClientRpcCommands::RunShellCommand(
                generated::RunShellCommand {
                    command: parse_field(command)?,
                    id: Some(parse_field(id)?),
                    timeout: None,
                    type_: "run_shell".to_owned(),
                },
            ))
        }

        /// Check PyPI for a newer compatible Wisp release.
        pub fn check_update(id: &str) -> Result<Self, super::ProtocolDecodeError> {
            build_command(generated::WispTypedClientRpcCommands::CheckUpdateCommand(
                generated::CheckUpdateCommand {
                    id: Some(parse_field(id)?),
                    type_: "check_update".to_owned(),
                },
            ))
        }

        /// Install the latest compatible Wisp release through `uv tool`.
        pub fn install_update(
            id: &str,
            target_version: Option<&str>,
        ) -> Result<Self, super::ProtocolDecodeError> {
            build_command(generated::WispTypedClientRpcCommands::InstallUpdateCommand(
                generated::InstallUpdateCommand {
                    id: Some(parse_field(id)?),
                    target_version: target_version.map(parse_field).transpose()?,
                    type_: "install_update".to_owned(),
                },
            ))
        }

        /// Inspect sanitized user settings, effective settings, and active overrides.
        pub fn get_settings(id: &str) -> Result<Self, super::ProtocolDecodeError> {
            build_command(generated::WispTypedClientRpcCommands::GetSettingsCommand(
                generated::GetSettingsCommand {
                    id: Some(parse_field(id)?),
                    type_: "get_settings".to_owned(),
                },
            ))
        }

        /// Atomically update or clear safe user-level settings in `~/.wisp/settings.json`.
        pub fn update_settings(
            id: &str,
            update: &UserSettingsUpdate,
        ) -> Result<Self, super::ProtocolDecodeError> {
            let protected_paths = update
                .protected_paths
                .as_ref()
                .map(|paths| {
                    paths
                        .iter()
                        .map(|path| parse_field(path))
                        .collect::<Result<Vec<_>, _>>()
                })
                .transpose()?;
            let tui_keybindings = update
                .tui_keybindings
                .as_ref()
                .map(|bindings| {
                    bindings
                        .iter()
                        .map(|(action, chords)| {
                            let parsed_action = parse_field(action)?;
                            let parsed_chords = chords
                                .iter()
                                .map(|chord| parse_field(chord))
                                .collect::<Result<Vec<_>, _>>()?;
                            Ok((parsed_action, parsed_chords))
                        })
                        .collect::<Result<std::collections::HashMap<_, _>, super::ProtocolDecodeError>>()
                })
                .transpose()?;
            let retry = update
                .retry
                .as_ref()
                .map(|retry| generated::RpcRetrySettingsInput {
                    base_delay_seconds: retry.base_delay_seconds,
                    max_delay_seconds: retry.max_delay_seconds,
                    max_retries: retry.max_retries,
                });
            let openai_compatible = update
                .openai_compatible
                .as_ref()
                .map(|endpoint| {
                    Ok(generated::RpcOpenAiCompatibleSettingsInput {
                        base_url: parse_field(&endpoint.base_url)?,
                        ca_bundle: endpoint.ca_bundle.as_deref().map(parse_field).transpose()?,
                        default_model: parse_field(&endpoint.default_model)?,
                        provider_name: parse_field(&endpoint.provider_name)?,
                        requires_api_key: endpoint.requires_api_key,
                    })
                })
                .transpose()?;
            build_command(
                generated::WispTypedClientRpcCommands::UpdateSettingsCommand(
                    generated::UpdateSettingsCommand {
                        auto_compaction_enabled: update.auto_compaction_enabled,
                        clear: update
                            .clear
                            .iter()
                            .copied()
                            .map(UserSettingKey::into_wire)
                            .collect(),
                        codemode: update.codemode,
                        codemode_presentation: update
                            .codemode_presentation
                            .map(CodemodePresentation::into_wire),
                        codex_read_timeout_seconds: update.codex_read_timeout_seconds,
                        context_reserve_tokens: update.context_reserve_tokens,
                        effort: update.effort.as_deref().map(parse_field).transpose()?,
                        id: Some(parse_field(id)?),
                        mcp_tool_exposure: update.mcp_tool_exposure.map(McpToolExposure::into_wire),
                        model: update.model.as_deref().map(parse_field).transpose()?,
                        openai_compatible,
                        protected_paths,
                        provider: update.provider.as_deref().map(parse_field).transpose()?,
                        retry,
                        subagent_model: update
                            .subagent_model
                            .as_deref()
                            .map(parse_field)
                            .transpose()?,
                        subagents: update.subagents,
                        tui_images: update.tui_images.map(TuiImageProtocol::into_wire),
                        tui_keybindings,
                        type_: "update_settings".to_owned(),
                        auto_session_title: update.auto_session_title,
                        wake_on_process_exit: update.wake_on_process_exit,
                        web_search: update.web_search,
                    },
                ),
            )
        }
    }

    pub fn deserialize(
        value: serde_json::Value,
    ) -> Result<WispTypedClientRpcCommands, super::ProtocolDecodeError> {
        super::deserialize_tagged_value(
            value,
            generated::deserialize_by_type,
            super::validate::validate_command,
        )
        .map(WispTypedClientRpcCommands)
    }
}

pub mod events {
    #[derive(Clone, Debug, serde::Deserialize, Eq, PartialEq)]
    pub struct PermissionState {
        pub mode: crate::commands::PermissionMode,
        pub saved_mode: Option<crate::commands::PermissionMode>,
        pub project_path: Option<String>,
        /// True in the home folder or a folder above it, where YOLO is never saved.
        #[serde(default)]
        pub session_only_yolo: bool,
        /// Saved per-project bash command-prefix allow rules, oldest first.
        #[serde(default)]
        pub command_allow_rules: Vec<String>,
    }

    /// Effective and persisted trust state for the active project root.
    #[derive(Clone, Debug, serde::Deserialize, Eq, PartialEq)]
    pub struct TrustState {
        pub project_path: String,
        pub trusted: bool,
        pub decision: Option<bool>,
        pub saved: Option<bool>,
        pub env_override: Option<bool>,
        #[serde(default)]
        pub broad_root: bool,
        #[serde(default)]
        pub ignored_saved_trust: bool,
    }

    /// Confirmation that an inactive saved session and its scratch folder were removed.
    #[derive(Clone, Debug, serde::Deserialize, Eq, PartialEq)]
    pub struct SessionDeletion {
        pub session_id: String,
        pub session_path: String,
        #[serde(default)]
        pub scratch_removed: bool,
    }

    /// Release status and update capability for the running Wisp installation.
    #[derive(Clone, Debug, serde::Deserialize, Eq, PartialEq)]
    pub struct UpdateStatusSnapshot {
        pub current_version: String,
        pub latest_version: String,
        #[serde(default)]
        pub update_available: bool,
        #[serde(default)]
        pub can_install: bool,
        pub update_command: Option<String>,
    }

    /// Confirmation that `install_update` installed a newer Wisp release.
    #[derive(Clone, Debug, serde::Deserialize, Eq, PartialEq)]
    pub struct UpdateInstalled {
        pub previous_version: String,
        pub installed_version: String,
        #[serde(default = "default_true")]
        pub restart_required: bool,
    }

    fn default_true() -> bool {
        true
    }

    /// User-configured retry bounds without exposing unrelated internals.
    #[derive(Clone, Debug, serde::Deserialize, PartialEq)]
    pub struct RetrySettingsSnapshot {
        pub max_retries: Option<i64>,
        pub base_delay_seconds: Option<f64>,
        pub max_delay_seconds: Option<f64>,
    }

    /// Sanitized OpenAI-compatible endpoint configuration.
    #[derive(Clone, Debug, serde::Deserialize, Eq, PartialEq)]
    pub struct OpenAICompatibleSettingsSnapshot {
        pub provider_name: String,
        pub base_url: String,
        pub default_model: String,
        #[serde(default = "default_true")]
        pub requires_api_key: bool,
        pub ca_bundle: Option<String>,
    }

    /// Sanitized MCP server entry persisted in user settings (no secret values).
    #[derive(Clone, Debug, serde::Deserialize, Eq, PartialEq)]
    pub struct SettingsMcpServerSummary {
        pub name: String,
        #[serde(default = "default_true")]
        pub enabled: bool,
        pub launch: McpServerLaunch,
    }

    /// Higher-precedence layer overriding a setting.
    #[derive(Clone, Copy, Debug, serde::Deserialize, Eq, PartialEq)]
    #[serde(rename_all = "snake_case")]
    pub enum SettingOverrideSource {
        Cli,
        Env,
        Project,
        Session,
    }

    /// Identifies one overridden setting field and its source layer.
    #[derive(Clone, Debug, serde::Deserialize, Eq, PartialEq)]
    pub struct SettingOverride {
        pub field: String,
        pub source: SettingOverrideSource,
    }

    /// Sanitized representation of persisted user settings in `~/.wisp/settings.json`.
    #[derive(Clone, Debug, serde::Deserialize, PartialEq)]
    pub struct UserSettingsValues {
        pub provider: Option<String>,
        pub model: Option<String>,
        pub effort: Option<String>,
        pub session_dir: Option<String>,
        pub auth_path: Option<String>,
        pub protected_paths: Option<Vec<String>>,
        pub retry: Option<RetrySettingsSnapshot>,
        pub codex_read_timeout_seconds: Option<f64>,
        pub context_reserve_tokens: Option<u64>,
        pub auto_compaction_enabled: Option<bool>,
        pub auto_session_title: Option<bool>,
        pub web_search: Option<bool>,
        pub wake_on_process_exit: Option<bool>,
        pub codemode: Option<bool>,
        pub codemode_presentation: Option<crate::commands::CodemodePresentation>,
        pub subagents: Option<bool>,
        pub subagent_model: Option<String>,
        #[serde(default)]
        pub mcp_servers: Vec<SettingsMcpServerSummary>,
        pub mcp_tool_exposure: Option<crate::commands::McpToolExposure>,
        pub openai_compatible: Option<OpenAICompatibleSettingsSnapshot>,
        pub tui_images: Option<crate::commands::TuiImageProtocol>,
        #[serde(default)]
        pub tui_keybindings: Option<std::collections::HashMap<String, Vec<String>>>,
    }

    /// Active runtime setting values resolved across CLI, env, project, user, and defaults.
    #[derive(Clone, Debug, serde::Deserialize, PartialEq)]
    pub struct EffectiveSettingsValues {
        pub provider: String,
        pub model: Option<String>,
        pub effort: Option<String>,
        pub session_dir: String,
        pub auth_path: String,
        #[serde(default)]
        pub protected_paths: Vec<String>,
        pub retry: RetrySettingsSnapshot,
        pub codex_read_timeout_seconds: f64,
        pub context_reserve_tokens: u64,
        pub auto_compaction_enabled: bool,
        #[serde(default = "default_true")]
        pub auto_session_title: bool,
        pub web_search: bool,
        pub wake_on_process_exit: Option<bool>,
        pub codemode: Option<bool>,
        #[serde(default)]
        pub codemode_presentation: crate::commands::CodemodePresentation,
        #[serde(default)]
        pub subagents: bool,
        pub subagent_model: Option<String>,
        #[serde(default)]
        pub mcp_servers: Vec<SettingsMcpServerSummary>,
        #[serde(default)]
        pub mcp_tool_exposure: crate::commands::McpToolExposure,
        pub openai_compatible: Option<OpenAICompatibleSettingsSnapshot>,
        pub tui_images: Option<crate::commands::TuiImageProtocol>,
        pub tui_keybindings: std::collections::HashMap<String, Vec<String>>,
    }

    /// Sanitized user and effective settings with override and reload attribution.
    #[derive(Clone, Debug, serde::Deserialize, PartialEq)]
    pub struct SettingsSnapshot {
        pub settings_path: String,
        #[serde(default)]
        pub user_only_fields: Vec<String>,
        pub user: UserSettingsValues,
        pub effective: EffectiveSettingsValues,
        #[serde(default)]
        pub overrides: Vec<SettingOverride>,
        #[serde(default)]
        pub applied: Vec<String>,
        #[serde(default)]
        pub restart_required: Vec<String>,
    }

    /// The session's codemode setting and whether its next run would offer the tool.
    #[derive(Clone, Debug, serde::Deserialize, Eq, PartialEq)]
    pub struct CodemodeState {
        pub setting: crate::commands::CodemodeSetting,
        /// The saved choice of tools presented to the model.
        #[serde(default)]
        pub presentation: crate::commands::CodemodePresentation,
        /// The presentation the next run can use, falling back when codemode-only is unavailable.
        #[serde(default)]
        pub effective_presentation: crate::commands::CodemodePresentation,
        /// Whether the backend has the `codemode` extra installed.
        pub available: bool,
        /// Whether a run started now would offer the tool.
        pub offered: bool,
        /// The setting `WISP_CODEMODE` gives, which outranks the saved one at startup.
        pub env_setting: Option<crate::commands::CodemodeSetting>,
        /// The MCP tools a run started now may use.
        pub mcp_tools: u64,
        /// How many of them a script may call: those `tool_safety` marks read-only,
        /// less any a run sending its MCP tools directly cannot call by name.
        pub scriptable_mcp_tools: u64,
    }

    /// The session's subagents setting and what its next run's subagents would use.
    #[derive(Clone, Debug, Default, serde::Deserialize, Eq, PartialEq)]
    pub struct SubagentsState {
        /// Whether runs offer the `spawn_agent` tool.
        pub enabled: bool,
        /// Whether a run started now would offer the tool.
        pub offered: bool,
        /// What `WISP_SUBAGENTS` sets, which outranks the saved setting at startup.
        pub env_enabled: Option<bool>,
        /// The `subagent_model` user setting, if any.
        pub model: Option<String>,
        /// The model a subagent that starts fresh would use now.
        pub model_in_use: Option<String>,
        /// What `WISP_SUBAGENT_MODEL` names, which outranks the saved setting at startup.
        #[serde(default)]
        pub env_model: Option<String>,
        /// The tools a subagent of a run started now could use.
        #[serde(default)]
        pub tools: Vec<String>,
        /// The tools that run offers which a subagent is refused.
        #[serde(default)]
        pub refused_tools: Vec<String>,
        /// Each way a subagent can start, as one started now would be set up.
        #[serde(default)]
        pub kinds: Vec<SubagentKind>,
        /// Tool rounds each subagent may take.
        #[serde(default)]
        pub max_tool_rounds: u64,
        /// Tasks one `spawn_agent` call may hand out.
        #[serde(default)]
        pub max_tasks: u64,
        /// Subagents that work at once.
        #[serde(default)]
        pub max_parallel: u64,
        /// Bytes of one subagent's report that are kept.
        #[serde(default)]
        pub report_max_bytes: u64,
    }

    /// One way a subagent starts: `fresh` from its task alone, `fork` from the conversation.
    #[derive(Clone, Debug, serde::Deserialize, Eq, PartialEq)]
    pub struct SubagentKind {
        /// `fresh` or `fork`.
        pub name: String,
        /// The model it would be asked on; None is the provider's default.
        pub model: Option<String>,
        /// The reasoning effort it would be asked at; None is the model's default.
        pub effort: Option<String>,
        /// What it is told about being a subagent.
        pub instructions: String,
    }

    pub use crate::context::{
        CompactionCompleted, CompactionOutcome, CompactionPolicyStatus, CompactionReason,
        CompactionStarted, ContextAccountingMethod, ContextBreakdown, ContextBudget,
        ContextEstimate, ContextEstimated, ContextItem, ContextSource, ContextSourceItem,
        ContextSourceUsage, ContextTurnGrowth, SessionBranchSummary, SessionCacheSummary,
        SessionCostSummary, SessionStats, SessionTokenUsage,
    };
    pub use crate::discovery::{
        InstalledPluginSummary, MarketplacePluginEntry, MarketplaceSourceKind, McpHeaderFrom,
        McpServerLaunch, McpServerPreview, McpServerSnapshot, McpServerStatus, McpSignIn,
        McpStatusSnapshot, PendingProjectMarketplace, PendingProjectPlugin, PluginCommandEntry,
        PluginDiagnostic, PluginDiagnosticSeverity, PluginMarketplaceSummary,
        PluginMcpServerSummary, PluginScope, PluginsSnapshot, SkillCatalogEntry,
        SkillCatalogSnapshot, SkillDiagnostic, SkillDiagnosticSeverity, SkillSource,
        is_valid_plugin_command_name,
    };
    #[allow(clippy::all, dead_code, unused_imports)]
    pub mod wire {
        include!(concat!(env!("OUT_DIR"), "/events.rs"));
    }

    validated_wire_wrapper!(
        tagged WispCurrentLiveEventOutput,
        wire::WispCurrentLiveEventOutput,
        wire::deserialize_by_type,
        super::validate::validate_event
    );

    /// Relative project entry authorized for display, not for subsequent file access.
    #[derive(Clone, Debug, serde::Deserialize, Eq, PartialEq)]
    pub struct ProjectFileEntry {
        pub path: String,
        pub kind: ProjectFileKind,
    }

    #[derive(Clone, Copy, Debug, serde::Deserialize, Eq, PartialEq)]
    #[serde(rename_all = "lowercase")]
    pub enum ProjectFileKind {
        File,
        Directory,
    }

    #[derive(Clone, Debug, serde::Deserialize, Eq, PartialEq)]
    pub struct ProjectFileSnapshot {
        pub generation: u64,
        pub entries: Vec<ProjectFileEntry>,
        pub truncated: bool,
    }

    /// Command metadata needed for frontend discovery. Execution remains local to each frontend.
    #[derive(Clone, Debug, serde::Deserialize, Eq, PartialEq)]
    pub struct CommandDescriptor {
        pub name: String,
        pub description: String,
        pub slash_command: String,
        pub slash_aliases: Vec<String>,
        pub order: i64,
    }

    /// Terminal result projected from a validated `rpc.command.finished` event.
    #[derive(Clone, Debug, Eq, PartialEq)]
    pub enum CommandFinishedOutcome {
        Succeeded,
        Failed { error: Option<String> },
    }

    /// Lifecycle metadata for one canonical catalog model.
    #[derive(Clone, Debug, serde::Deserialize, Eq, PartialEq)]
    #[serde(rename_all = "lowercase")]
    pub enum ModelLifecycle {
        Stable,
        Preview,
        Legacy,
    }

    /// One canonical model exposed by a provider.
    #[derive(Clone, Debug, serde::Deserialize, Eq, PartialEq)]
    pub struct ModelCatalogEntry {
        pub id: String,
        pub lifecycle: Option<ModelLifecycle>,
        pub effort_levels: Vec<String>,
        /// The level the provider uses when a request names none, when documented.
        pub default_effort: Option<String>,
    }

    /// One catalog provider and its runtime availability.
    #[derive(Clone, Debug, serde::Deserialize, Eq, PartialEq)]
    pub struct ModelCatalogProvider {
        pub name: String,
        pub display_name: String,
        pub default_model: String,
        pub available: bool,
        pub models: Vec<ModelCatalogEntry>,
    }

    /// Backend-authoritative current model selection.
    #[derive(Clone, Debug, serde::Deserialize, Eq, PartialEq)]
    pub struct ModelSelection {
        pub provider: String,
        pub model: Option<String>,
        pub effective_model: Option<String>,
        pub catalog_model: Option<String>,
        pub effort: Option<String>,
        /// Whether the selected model takes images, as the backend enforces it.
        #[serde(default)]
        pub image_input: bool,
        /// Raw image bytes one request may carry; zero without image input.
        #[serde(default)]
        pub max_request_image_bytes: u64,
    }

    /// Bounded picker-relevant model catalog snapshot.
    #[derive(Clone, Debug, serde::Deserialize, Eq, PartialEq)]
    pub struct ModelCatalogSnapshot {
        pub selection: ModelSelection,
        pub providers: Vec<ModelCatalogProvider>,
    }

    /// One sanitized authentication method in the connection catalog.
    #[derive(Clone, Debug, serde::Deserialize, Eq, PartialEq)]
    pub struct ConnectionMethodSnapshot {
        pub provider: String,
        pub label: String,
        pub kind: String,
        pub source: String,
        pub environment_variable: Option<String>,
        pub oauth_expires_at: Option<String>,
        pub has_stored_credential: bool,
    }

    /// One provider family in the connection catalog.
    #[derive(Clone, Debug, serde::Deserialize, Eq, PartialEq)]
    pub struct ConnectionProviderSnapshot {
        pub id: String,
        pub label: String,
        pub methods: Vec<ConnectionMethodSnapshot>,
    }

    /// Bounded sanitized connection catalog snapshot.
    #[derive(Clone, Debug, serde::Deserialize, Eq, PartialEq)]
    pub struct ConnectionCatalogSnapshot {
        pub providers: Vec<ConnectionProviderSnapshot>,
    }

    /// One user-visible device-code challenge for an exact command.
    #[derive(Clone, Debug, serde::Deserialize, Eq, PartialEq)]
    pub struct DeviceCodeChallenge {
        pub provider: String,
        pub verification_uri: String,
        pub user_code: String,
    }

    /// One monotonic device-code polling update for an exact command.
    #[derive(Clone, Debug, serde::Deserialize, Eq, PartialEq)]
    pub struct DeviceCodeProgress {
        pub provider: String,
        pub attempt: u32,
    }

    fn retry_snapshot_from_wire(wire: &wire::RpcRetrySettingsSnapshot) -> RetrySettingsSnapshot {
        RetrySettingsSnapshot {
            max_retries: wire.max_retries,
            base_delay_seconds: wire.base_delay_seconds,
            max_delay_seconds: wire.max_delay_seconds,
        }
    }

    fn settings_mcp_summary_from_wire(
        wire: &wire::RpcSettingsMcpServerSummary,
    ) -> SettingsMcpServerSummary {
        SettingsMcpServerSummary {
            name: owned_str(&wire.name),
            enabled: wire.enabled,
            launch: McpServerLaunch::from(&wire.launch),
        }
    }

    fn openai_compatible_from_wire(
        wire: &wire::RpcOpenAiCompatibleSettingsSnapshot,
    ) -> OpenAICompatibleSettingsSnapshot {
        OpenAICompatibleSettingsSnapshot {
            provider_name: owned_str(&wire.provider_name),
            base_url: owned_str(&wire.base_url),
            default_model: owned_str(&wire.default_model),
            requires_api_key: wire.requires_api_key,
            ca_bundle: wire.ca_bundle.as_deref().map(|value| owned_str(value)),
        }
    }

    fn codemode_presentation_from_wire(
        wire: &wire::CodemodePresentation,
    ) -> crate::commands::CodemodePresentation {
        match wire {
            wire::CodemodePresentation::DirectAndCodemode => {
                crate::commands::CodemodePresentation::DirectAndCodemode
            }
            wire::CodemodePresentation::CodemodeOnly => {
                crate::commands::CodemodePresentation::CodemodeOnly
            }
        }
    }

    fn mcp_tool_exposure_from_wire(
        wire: &wire::McpToolExposure,
    ) -> crate::commands::McpToolExposure {
        match wire {
            wire::McpToolExposure::Auto => crate::commands::McpToolExposure::Auto,
            wire::McpToolExposure::Direct => crate::commands::McpToolExposure::Direct,
            wire::McpToolExposure::OnDemand => crate::commands::McpToolExposure::OnDemand,
        }
    }

    fn tui_image_protocol_from_wire(
        wire: &wire::TuiImageProtocol,
    ) -> crate::commands::TuiImageProtocol {
        match wire {
            wire::TuiImageProtocol::Auto => crate::commands::TuiImageProtocol::Auto,
            wire::TuiImageProtocol::KittyUnicode => crate::commands::TuiImageProtocol::KittyUnicode,
            wire::TuiImageProtocol::Kitty => crate::commands::TuiImageProtocol::Kitty,
            wire::TuiImageProtocol::Iterm2 => crate::commands::TuiImageProtocol::Iterm2,
            wire::TuiImageProtocol::Sixel => crate::commands::TuiImageProtocol::Sixel,
            wire::TuiImageProtocol::Halfblock => crate::commands::TuiImageProtocol::Halfblock,
        }
    }

    fn owned_str(value: &str) -> String {
        value.to_owned()
    }

    impl WispCurrentLiveEventOutput {
        /// Borrow the validated, discriminator-typed wire representation of this event.
        pub fn payload(&self) -> &wire::WispCurrentLiveEventOutput {
            &self.0
        }

        /// Return the unsolicited display lines shown while startup history loads.
        pub fn startup_history_preview(&self) -> Option<Vec<String>> {
            match self.payload() {
                wire::WispCurrentLiveEventOutput::RpcStartupHistoryPreview(event) => Some(
                    event
                        .lines
                        .iter()
                        .map(|line| line.as_str().to_owned())
                        .collect(),
                ),
                _ => None,
            }
        }

        /// Project safe metadata for one exact request; hierarchy and matching stay local.
        pub fn project_files(&self, id: &str) -> Option<ProjectFileSnapshot> {
            match self.payload() {
                wire::WispCurrentLiveEventOutput::RpcProjectFilesReported(event)
                    if event.command_id.as_str() == id =>
                {
                    Some(ProjectFileSnapshot {
                        generation: event.generation.get(),
                        entries: event
                            .entries
                            .iter()
                            .map(|entry| ProjectFileEntry {
                                path: entry.path.to_string(),
                                kind: match entry.kind {
                                    wire::RpcProjectFileKind::File => ProjectFileKind::File,
                                    wire::RpcProjectFileKind::Directory => {
                                        ProjectFileKind::Directory
                                    }
                                },
                            })
                            .collect(),
                        truncated: event.truncated,
                    })
                }
                _ => None,
            }
        }

        /// Clear earlier snapshots when the backend changes discovery policy.
        pub fn project_files_invalidated(&self) -> Option<u64> {
            match self.payload() {
                wire::WispCurrentLiveEventOutput::ProjectFilesInvalidated(event) => {
                    Some(event.generation.get())
                }
                _ => None,
            }
        }

        /// Project a skill catalog for one exact inspection request.
        pub fn skill_catalog(&self, id: &str) -> Option<SkillCatalogSnapshot> {
            match self.payload() {
                wire::WispCurrentLiveEventOutput::RpcSkillsReported(event)
                    if event.command_id == id =>
                {
                    Some(SkillCatalogSnapshot::from(&event.catalog))
                }
                _ => None,
            }
        }

        /// Project plugin marketplaces and installed plugins for one exact request.
        pub fn plugins_snapshot(&self, id: &str) -> Option<PluginsSnapshot> {
            match self.payload() {
                wire::WispCurrentLiveEventOutput::RpcPluginsReported(event)
                    if event.command_id == id =>
                {
                    Some(PluginsSnapshot::from(&event.snapshot))
                }
                _ => None,
            }
        }

        /// Project the authoritative plugin catalog broadcast after a project/trust transition.
        pub fn updated_plugins_snapshot(&self) -> Option<PluginsSnapshot> {
            match self.payload() {
                wire::WispCurrentLiveEventOutput::PluginsCatalogUpdated(event) => {
                    Some(PluginsSnapshot::from(&event.snapshot))
                }
                _ => None,
            }
        }

        /// Project the authoritative catalog broadcast after a trust transition.
        pub fn updated_skill_catalog(&self) -> Option<SkillCatalogSnapshot> {
            match self.payload() {
                wire::WispCurrentLiveEventOutput::SkillCatalogUpdated(event) => {
                    Some(SkillCatalogSnapshot::from(&event.catalog))
                }
                _ => None,
            }
        }

        /// Project sanitized MCP status for one exact inspection request.
        pub fn mcp_status(&self, id: &str) -> Option<McpStatusSnapshot> {
            match self.payload() {
                wire::WispCurrentLiveEventOutput::RpcMcpStatusReported(event)
                    if event.command_id == id =>
                {
                    Some(McpStatusSnapshot::from(&event.status))
                }
                _ => None,
            }
        }

        /// Project the status broadcast once servers that were connecting at startup settle.
        pub fn updated_mcp_status(&self) -> Option<McpStatusSnapshot> {
            match self.payload() {
                wire::WispCurrentLiveEventOutput::McpStatusUpdated(event) => {
                    Some(McpStatusSnapshot::from(&event.status))
                }
                _ => None,
            }
        }

        /// Project the servers parsed from a pasted snippet for one exact request.
        pub fn mcp_snippet_preview(&self, id: &str) -> Option<Vec<McpServerPreview>> {
            match self.payload() {
                wire::WispCurrentLiveEventOutput::RpcMcpSnippetPreviewed(event)
                    if event.command_id == id =>
                {
                    Some(event.servers.iter().map(McpServerPreview::from).collect())
                }
                _ => None,
            }
        }

        /// Project a statistics snapshot for one exact command.
        pub fn session_stats(&self, id: &str) -> Option<SessionStats> {
            match self.payload() {
                wire::WispCurrentLiveEventOutput::SessionStatsReported(event)
                    if event.command_id == id =>
                {
                    Some(SessionStats::from(&event.stats))
                }
                _ => None,
            }
        }

        /// Project the budget at a provider request boundary.
        pub fn context_estimated(&self) -> Option<ContextEstimated> {
            match self.payload() {
                wire::WispCurrentLiveEventOutput::ContextEstimated(event) => {
                    Some(ContextEstimated::from(event))
                }
                _ => None,
            }
        }

        pub fn compaction_started(&self) -> Option<CompactionStarted> {
            match self.payload() {
                wire::WispCurrentLiveEventOutput::CompactionStarted(event) => {
                    Some(CompactionStarted::from(event))
                }
                _ => None,
            }
        }

        pub fn compaction_completed(&self) -> Option<CompactionCompleted> {
            match self.payload() {
                wire::WispCurrentLiveEventOutput::CompactionCompleted(event) => {
                    Some(CompactionCompleted::from(event))
                }
                _ => None,
            }
        }

        /// Return the stable static event discriminator for this validated payload.
        pub fn event_type_str(&self) -> &'static str {
            self.0.event_type_str()
        }

        /// Return the stable event discriminator for diagnostic display.
        pub fn event_type(&self) -> String {
            self.event_type_str().to_owned()
        }

        /// Project trust state reported for one exact command.
        pub fn trust_state(&self, id: &str) -> Option<TrustState> {
            let wire::WispCurrentLiveEventOutput::RpcTrustReported(event) = self.payload() else {
                return None;
            };
            if event.command_id != id {
                return None;
            }
            Some(TrustState {
                project_path: owned_str(&event.trust.project_path),
                trusted: event.trust.trusted,
                decision: event.trust.decision,
                saved: event.trust.saved,
                env_override: event.trust.env_override,
                broad_root: event.trust.broad_root,
                ignored_saved_trust: event.trust.ignored_saved_trust,
            })
        }

        /// Project deleted-session confirmation for one exact command.
        pub fn session_deleted(&self, id: &str) -> Option<SessionDeletion> {
            let wire::WispCurrentLiveEventOutput::RpcSessionDeleted(event) = self.payload() else {
                return None;
            };
            if event.command_id != id {
                return None;
            }
            Some(SessionDeletion {
                session_id: owned_str(&event.session_id),
                session_path: owned_str(&event.session_path),
                scratch_removed: event.scratch_removed,
            })
        }

        /// Project release check status for one exact command.
        pub fn update_status(&self, id: &str) -> Option<UpdateStatusSnapshot> {
            let wire::WispCurrentLiveEventOutput::RpcUpdateStatusReported(event) = self.payload()
            else {
                return None;
            };
            if event.command_id.as_str() != id {
                return None;
            }
            Some(UpdateStatusSnapshot {
                current_version: owned_str(&event.update.current_version),
                latest_version: owned_str(&event.update.latest_version),
                update_available: event.update.update_available,
                can_install: event.update.can_install,
                update_command: event
                    .update
                    .update_command
                    .as_deref()
                    .map(|value| owned_str(value)),
            })
        }

        /// Project release installation confirmation for one exact command.
        pub fn update_installed(&self, id: &str) -> Option<UpdateInstalled> {
            let wire::WispCurrentLiveEventOutput::RpcUpdateInstalled(event) = self.payload() else {
                return None;
            };
            if event.command_id.as_str() != id {
                return None;
            }
            Some(UpdateInstalled {
                previous_version: owned_str(&event.previous_version),
                installed_version: owned_str(&event.installed_version),
                restart_required: event.restart_required,
            })
        }

        /// Project sanitized settings snapshot for one exact command.
        pub fn settings_snapshot(&self, id: &str) -> Option<SettingsSnapshot> {
            let wire::WispCurrentLiveEventOutput::RpcSettingsReported(event) = self.payload()
            else {
                return None;
            };
            if event.command_id.as_str() != id {
                return None;
            }
            let s = &event.settings;
            Some(SettingsSnapshot {
                settings_path: s.settings_path.clone(),
                user_only_fields: s.user_only_fields.iter().map(|f| owned_str(f)).collect(),
                user: UserSettingsValues {
                    provider: s.user.provider.clone(),
                    model: s.user.model.clone(),
                    effort: s.user.effort.clone(),
                    session_dir: s.user.session_dir.clone(),
                    auth_path: s.user.auth_path.clone(),
                    protected_paths: s.user.protected_paths.clone(),
                    retry: s.user.retry.as_ref().map(retry_snapshot_from_wire),
                    codex_read_timeout_seconds: s.user.codex_read_timeout_seconds,
                    context_reserve_tokens: s.user.context_reserve_tokens,
                    auto_compaction_enabled: s.user.auto_compaction_enabled,
                    auto_session_title: s.user.auto_session_title,
                    web_search: s.user.web_search,
                    wake_on_process_exit: s.user.wake_on_process_exit,
                    codemode: s.user.codemode,
                    codemode_presentation: s
                        .user
                        .codemode_presentation
                        .as_ref()
                        .map(codemode_presentation_from_wire),
                    subagents: s.user.subagents,
                    subagent_model: s.user.subagent_model.clone(),
                    mcp_servers: s
                        .user
                        .mcp_servers
                        .iter()
                        .map(settings_mcp_summary_from_wire)
                        .collect(),
                    mcp_tool_exposure: s
                        .user
                        .mcp_tool_exposure
                        .as_ref()
                        .map(mcp_tool_exposure_from_wire),
                    openai_compatible: s
                        .user
                        .openai_compatible
                        .as_ref()
                        .map(openai_compatible_from_wire),
                    tui_images: s.user.tui_images.as_ref().map(tui_image_protocol_from_wire),
                    tui_keybindings: s.user.tui_keybindings.clone(),
                },
                effective: EffectiveSettingsValues {
                    provider: owned_str(&s.effective.provider),
                    model: s.effective.model.clone(),
                    effort: s.effective.effort.clone(),
                    session_dir: owned_str(&s.effective.session_dir),
                    auth_path: owned_str(&s.effective.auth_path),
                    protected_paths: s.effective.protected_paths.clone(),
                    retry: retry_snapshot_from_wire(&s.effective.retry),
                    codex_read_timeout_seconds: s.effective.codex_read_timeout_seconds,
                    context_reserve_tokens: s.effective.context_reserve_tokens,
                    auto_compaction_enabled: s.effective.auto_compaction_enabled,
                    auto_session_title: s.effective.auto_session_title,
                    web_search: s.effective.web_search,
                    wake_on_process_exit: s.effective.wake_on_process_exit,
                    codemode: s.effective.codemode,
                    codemode_presentation: codemode_presentation_from_wire(
                        &s.effective.codemode_presentation,
                    ),
                    subagents: s.effective.subagents,
                    subagent_model: s.effective.subagent_model.clone(),
                    mcp_servers: s
                        .effective
                        .mcp_servers
                        .iter()
                        .map(settings_mcp_summary_from_wire)
                        .collect(),
                    mcp_tool_exposure: mcp_tool_exposure_from_wire(&s.effective.mcp_tool_exposure),
                    openai_compatible: s
                        .effective
                        .openai_compatible
                        .as_ref()
                        .map(openai_compatible_from_wire),
                    tui_images: s
                        .effective
                        .tui_images
                        .as_ref()
                        .map(tui_image_protocol_from_wire),
                    tui_keybindings: s.effective.tui_keybindings.clone(),
                },
                overrides: s
                    .overrides
                    .iter()
                    .map(|item| SettingOverride {
                        field: owned_str(&item.field),
                        source: match item.source {
                            wire::RpcSettingOverrideSource::Cli => SettingOverrideSource::Cli,
                            wire::RpcSettingOverrideSource::Env => SettingOverrideSource::Env,
                            wire::RpcSettingOverrideSource::Project => {
                                SettingOverrideSource::Project
                            }
                            wire::RpcSettingOverrideSource::Session => {
                                SettingOverrideSource::Session
                            }
                        },
                    })
                    .collect(),
                applied: s.applied.iter().map(|f| owned_str(f)).collect(),
                restart_required: s.restart_required.iter().map(|f| owned_str(f)).collect(),
            })
        }

        /// Project command discovery for one exact request.
        pub fn command_catalog(&self, id: &str) -> Option<Vec<CommandDescriptor>> {
            match self.payload() {
                wire::WispCurrentLiveEventOutput::RpcCommandsReported(event)
                    if event.command_id == id =>
                {
                    Some(
                        event
                            .commands
                            .iter()
                            .map(|command| CommandDescriptor {
                                name: command.name.to_string(),
                                description: command.description.to_string(),
                                slash_command: command.slash_command.to_string(),
                                slash_aliases: command
                                    .slash_aliases
                                    .iter()
                                    .map(|alias| owned_str(alias))
                                    .collect(),
                                order: command.order,
                            })
                            .collect(),
                    )
                }
                _ => None,
            }
        }

        /// Project only mode; other snapshot fields must not overwrite live frontend state.
        pub fn agent_mode(&self, id: &str) -> Option<super::commands::AgentMode> {
            match self.payload() {
                wire::WispCurrentLiveEventOutput::RpcStateReported(event)
                    if event.command_id == id =>
                {
                    Some(match event.state.mode {
                        wire::AgentMode::Build => super::commands::AgentMode::Build,
                        wire::AgentMode::Plan => super::commands::AgentMode::Plan,
                    })
                }
                _ => None,
            }
        }

        /// Project the model catalog reported for one exact command.
        pub fn model_catalog(&self, id: &str) -> Option<ModelCatalogSnapshot> {
            let wire::WispCurrentLiveEventOutput::RpcModelCatalogReported(event) = self.payload()
            else {
                return None;
            };
            if event.command_id != id {
                return None;
            }
            let selection = &event.catalog.selection;
            Some(ModelCatalogSnapshot {
                selection: ModelSelection {
                    provider: owned_str(&selection.provider),
                    model: selection.model.as_deref().cloned(),
                    effective_model: selection.effective_model.as_deref().cloned(),
                    catalog_model: selection.catalog_model.as_deref().cloned(),
                    effort: selection.effort.as_deref().cloned(),
                    image_input: selection.image_input,
                    max_request_image_bytes: selection.max_request_image_bytes,
                },
                providers: event
                    .catalog
                    .providers
                    .iter()
                    .map(|provider| ModelCatalogProvider {
                        name: owned_str(&provider.name),
                        display_name: owned_str(&provider.display_name),
                        default_model: owned_str(&provider.default_model),
                        available: provider.available,
                        models: provider
                            .models
                            .iter()
                            .map(|model| ModelCatalogEntry {
                                id: owned_str(&model.id),
                                lifecycle: model.lifecycle.as_ref().map(
                                    |lifecycle| match lifecycle {
                                        wire::RpcModelCatalogEntryLifecycle::Stable => {
                                            ModelLifecycle::Stable
                                        }
                                        wire::RpcModelCatalogEntryLifecycle::Preview => {
                                            ModelLifecycle::Preview
                                        }
                                        wire::RpcModelCatalogEntryLifecycle::Legacy => {
                                            ModelLifecycle::Legacy
                                        }
                                    },
                                ),
                                effort_levels: model
                                    .effort_levels
                                    .iter()
                                    .map(|level| owned_str(level))
                                    .collect(),
                                default_effort: model.default_effort.as_deref().cloned(),
                            })
                            .collect(),
                    })
                    .collect(),
            })
        }

        /// Project the connection catalog reported for one exact command.
        pub fn connection_catalog(&self, id: &str) -> Option<ConnectionCatalogSnapshot> {
            let wire::WispCurrentLiveEventOutput::RpcConnectionCatalogReported(event) =
                self.payload()
            else {
                return None;
            };
            if event.command_id != id {
                return None;
            }
            Some(ConnectionCatalogSnapshot {
                providers: event
                    .catalog
                    .providers
                    .iter()
                    .map(|provider| ConnectionProviderSnapshot {
                        id: owned_str(&provider.id),
                        label: owned_str(&provider.label),
                        methods: provider
                            .methods
                            .iter()
                            .map(|method| ConnectionMethodSnapshot {
                                provider: owned_str(&method.provider),
                                label: owned_str(&method.label),
                                kind: method.kind.to_string(),
                                source: method.source.to_string(),
                                environment_variable: method
                                    .environment_variable
                                    .as_deref()
                                    .cloned(),
                                oauth_expires_at: method.oauth_expires_at.as_deref().cloned(),
                                has_stored_credential: method.has_stored_credential,
                            })
                            .collect(),
                    })
                    .collect(),
            })
        }

        /// Project the device-code challenge reported for one exact command.
        pub fn device_code(&self, id: &str) -> Option<DeviceCodeChallenge> {
            match self.payload() {
                wire::WispCurrentLiveEventOutput::RpcDeviceCodeReported(event)
                    if event.command_id == id =>
                {
                    Some(DeviceCodeChallenge {
                        provider: owned_str(&event.provider),
                        verification_uri: owned_str(&event.verification_uri),
                        user_code: owned_str(&event.user_code),
                    })
                }
                _ => None,
            }
        }

        /// Project the device-code polling progress reported for one exact command.
        pub fn device_code_progress(&self, id: &str) -> Option<DeviceCodeProgress> {
            let wire::WispCurrentLiveEventOutput::RpcDeviceCodeProgressReported(event) =
                self.payload()
            else {
                return None;
            };
            if event.command_id != id {
                return None;
            }
            Some(DeviceCodeProgress {
                provider: owned_str(&event.provider),
                attempt: u32::try_from(u64::from(event.attempt)).ok()?,
            })
        }

        /// Project the terminal outcome for one exact command, if this is its event.
        pub fn command_finished_outcome(
            &self,
            id: &str,
            command_type: &str,
        ) -> Option<CommandFinishedOutcome> {
            match self.payload() {
                wire::WispCurrentLiveEventOutput::RpcCommandFinished(event)
                    if event.command_id == id && event.command_type == command_type =>
                {
                    Some(if event.ok {
                        CommandFinishedOutcome::Succeeded
                    } else {
                        CommandFinishedOutcome::Failed {
                            error: event.error.clone(),
                        }
                    })
                }
                _ => None,
            }
        }

        /// Check for the successful terminal event of one typed command.
        pub fn successful_command_finished(&self, id: &str, command_type: &str) -> bool {
            self.command_finished_outcome(id, command_type)
                == Some(CommandFinishedOutcome::Succeeded)
        }
    }

    pub fn deserialize(
        value: serde_json::Value,
    ) -> Result<WispCurrentLiveEventOutput, super::ProtocolDecodeError> {
        super::deserialize_tagged_value(
            value,
            wire::deserialize_by_type,
            super::validate::validate_event,
        )
        .map(WispCurrentLiveEventOutput)
    }
}
