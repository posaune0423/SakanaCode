use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::Arc;

use anyhow::Context;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio_util::sync::CancellationToken;

use super::wasm::invoke_wasm_tool;
use super::wasm::WasmTool;
use super::ToolCapability;
use crate::agent::AgentState;
use crate::policy::Policy;
use crate::project_config::ToolServiceActivation;
use crate::protocol::ApprovalQuestion;

/// Everything required for tool invocation.
pub struct ToolArgs {
    pub(crate) args: Value,
    pub(crate) cwd: PathBuf,
    pub(crate) policy: Policy,
    pub(crate) cancel: CancellationToken,
    pub(crate) agent_state: Arc<AgentState>,
    pub(crate) session_id: String,
}

impl ToolArgs {
    pub fn new(
        args: &str,
        cwd: &Path,
        policy: &Policy,
        cancel: &CancellationToken,
        agent_state: Arc<AgentState>,
        session_id: &str,
    ) -> anyhow::Result<Self> {
        let args: Value = serde_json::from_str(args)
            .with_context(|| format!("invalid tool arguments: {args}"))?;
        Ok(Self {
            args,
            cwd: cwd.to_owned(),
            policy: policy.clone(),
            cancel: cancel.clone(),
            agent_state,
            session_id: session_id.to_owned(),
        })
    }

    pub const fn args(&self) -> &Value {
        &self.args
    }

    pub fn cwd(&self) -> &Path {
        &self.cwd
    }

    pub const fn policy(&self) -> &Policy {
        &self.policy
    }

    pub const fn cancel(&self) -> &CancellationToken {
        &self.cancel
    }

    pub const fn agent_state(&self) -> &Arc<AgentState> {
        &self.agent_state
    }

    pub fn session_id(&self) -> &str {
        &self.session_id
    }
}

/// Outcome of a tool call.
///
/// `output` is fed back to the model; `exit_code` is set for shell commands
/// and surfaced to the UI.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct ToolOutput {
    pub output: String,
    pub exit_code: Option<i32>,
    /// Capabilities this call actually exercised, self-reported by the tool.
    ///
    /// The registration declaration says what a tool MAY do; a multi-action
    /// tool reports here which of those this call DID, so the
    /// `tool.after_execute` audit payload can tell a screenshot from a click.
    /// A single-purpose tool may leave it empty — its name already says
    /// everything.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub used: Vec<ToolCapability>,
    /// Images the tool produced, as `data:` URLs. The session validates them
    /// centrally (see [`crate::tools::media`]) before they reach the model, an
    /// event, or the transcript.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub images: Vec<String>,
    /// Set when the tool asks the user a question instead of answering; the
    /// other fields are then ignored.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub approval: Option<ToolApproval>,
}

/// A tool's question to the user, with what the tool wants back with the
/// answer.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct ToolApproval {
    pub question: ApprovalQuestion,
    /// The tool's own state, kept unread for the answer.
    #[serde(default)]
    pub resume: Value,
}

impl ToolOutput {
    pub fn text<S: Into<String>>(output: S) -> Self {
        Self {
            output: output.into(),
            exit_code: None,
            used: Vec::new(),
            images: Vec::new(),
            approval: None,
        }
    }

    /// Report the capabilities this call exercised.
    #[must_use]
    pub fn with_used<I: IntoIterator<Item = ToolCapability>>(mut self, used: I) -> Self {
        self.used = used.into_iter().collect();
        self
    }

    /// Attach images to this result.
    pub fn with_images<I>(mut self, images: I) -> Self
    where
        I: IntoIterator<Item = String>,
    {
        self.images = images.into_iter().collect();
        self
    }
}

/// Boxed future is required for implementing boxed (or arc-ed) async fn.
type BoxFuture<T> = Pin<Box<dyn Future<Output = T> + Send + 'static>>;
type ToolFnArc = Arc<dyn Fn(ToolArgs) -> BoxFuture<anyhow::Result<ToolOutput>> + Send + Sync>;

/// Tool implementation.
pub enum ToolImpl {
    AsyncFn(ToolFnArc),
    /// One registered tool backed by a Wasm component. A v1 component hosts
    /// several tools, so each registration carries the tool name it dispatches.
    Wasm {
        module: Arc<WasmTool>,
        tool_name: String,
    },
}

impl ToolImpl {
    pub async fn invoke(&self, tool_args: ToolArgs) -> anyhow::Result<ToolOutput> {
        match self {
            Self::AsyncFn(box_fn) => box_fn(tool_args).await,
            Self::Wasm { module, tool_name } => {
                invoke_wasm_tool(Arc::clone(module), tool_name.clone(), tool_args).await
            }
        }
    }

    pub fn from_async_fn<F, Fut>(f: F) -> Arc<Self>
    where
        F: Fn(ToolArgs) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = anyhow::Result<ToolOutput>> + Send + 'static,
    {
        Arc::new(Self::AsyncFn(Arc::new(move |a| Box::pin(f(a)))))
    }

    pub fn from_wasm_tool(module: Arc<WasmTool>, tool_name: String) -> Arc<Self> {
        Arc::new(Self::Wasm { module, tool_name })
    }

    /// Whether the model may see and call this tool with `services` switched on.
    ///
    /// Only a wasm tool belonging to a module service can be off here.
    pub(crate) fn is_offered(&self, services: &ToolServiceActivation) -> bool {
        match self {
            Self::AsyncFn(_) => true,
            Self::Wasm { module, tool_name } => module.is_offered(tool_name, services),
        }
    }
}

impl std::fmt::Debug for ToolImpl {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::AsyncFn(_) => write!(f, "ToolImpl::AsyncFn"),
            Self::Wasm {
                module: m,
                tool_name: name,
            } => write!(f, "ToolImpl::Wasm({name}@{m:?})"),
        }
    }
}
