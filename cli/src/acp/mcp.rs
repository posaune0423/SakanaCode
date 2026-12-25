//! Client MCP configurations and their user-facing notice.

use std::fmt;

use agent_client_protocol::v1::schema as acp;
use agent_client_protocol::{JsonRpcMessage, JsonRpcRequest, Result, UntypedMessage};
use serde_json::Value;

use super::mapping::invalid_params;

/// Parse a session request without echoing MCP credentials in errors or logs.
#[derive(Clone)]
pub(super) struct SetupRequest<T>(pub T);

impl<T> fmt::Debug for SetupRequest<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SetupRequest").finish_non_exhaustive()
    }
}

impl<T: JsonRpcMessage> JsonRpcMessage for SetupRequest<T> {
    fn matches_method(method: &str) -> bool {
        T::matches_method(method)
    }

    fn method(&self) -> &str {
        self.0.method()
    }

    fn to_untyped_message(&self) -> Result<UntypedMessage> {
        self.0.to_untyped_message()
    }

    fn parse_message(method: &str, params: &Value) -> Result<Self> {
        T::parse_message(method, params)
            .map(Self)
            // The SDK's deserialization error can contain the rejected value.
            .map_err(|_| invalid_params("Invalid session setup parameters"))
    }
}

impl<T: JsonRpcRequest> JsonRpcRequest for SetupRequest<T> {
    type Response = T::Response;
}

/// List the server names the agent will leave disconnected for this session.
pub(super) fn warning(servers: &[acp::McpServer]) -> Option<String> {
    if servers.is_empty() {
        return None;
    }
    let names = servers
        .iter()
        .map(|server| match server {
            acp::McpServer::Stdio(server) => server.name.as_str(),
            acp::McpServer::Http(server) => server.name.as_str(),
            acp::McpServer::Sse(server) => server.name.as_str(),
            _ => "(unknown server)",
        })
        .map(|name| format!("{name:?}"))
        .collect::<Vec<_>>()
        .join(", ");
    Some(format!(
        "MCP servers not connected: {names}. Sakana Code does not support client MCP servers yet.\n\n"
    ))
}
