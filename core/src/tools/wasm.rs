//! Wasm-backed LLM tools.
//!
//! Project config points at TOML manifests under `[runtime.wasm_tools]`; each
//! manifest names one Wasm component implementing the `sakanacode:tool/tool-module`
//! WIT world and declares the tool specs it provides as `[[tools]]` tables.
//! `invoke` selects a tool by name, so one component may register many tools.
//! Keeping the model-visible specs in the manifest (not inside the component)
//! means registration never instantiates the module and the specs stay
//! host-validated declarative data.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use super::auth_host;
use super::sidecar_host;

use anyhow::{bail, Context};
use semver::Version;
use serde::{Deserialize, Serialize};
use wasmtime::component::{Component, HasSelf, Linker};
use wasmtime::{Store, StoreLimits};
use wasmtime_wasi::{WasiCtxView, WasiView};
use wasmtime_wasi_http::{WasiHttpCtxView, WasiHttpView};

use super::registry::{ModuleSpec, ToolRegistry};
use super::tooldefs::{ToolArgs, ToolImpl, ToolOutput};
use super::ToolCapability;
use crate::client::protocol::ToolSpec;
use crate::constants::envkey::STD_TOOLS_DIR as ENV_STD_TOOLS_DIR;
use crate::constants::tool::auth::MAX_CREDENTIAL_BYTES;
use crate::constants::wasm_runtime::MAX_OUTPUT_BYTES as DEFAULT_MAX_OUTPUT_BYTES;
use crate::constants::wasm_runtime::MEMORY_MB as DEFAULT_MEMORY_MB;
use crate::constants::wasm_runtime::TIMEOUT_MS as DEFAULT_TIMEOUT_MS;
use crate::pathutils::{is_bare_file_name, native_separators};
use crate::policy::Policy;
use crate::project_config::{
    global_config_dir, global_config_path, ToolServiceActivation, ToolServiceGrants,
    UserWasmToolsConfig,
};
use crate::wasm_runtime::{
    build_default_linker, default_wasi_view_impls, load_embedded_wasm_component,
    load_wasm_component, run_wasm_with_deadline, shared_engine, store_limits, wasm_module_log,
    ManifestError, Preopen, WasiResources, WasmLinkConfig, WasmManifest, WasmManifestHeader,
};

#[allow(clippy::impl_trait_in_params, reason = "macro-generated code")]
mod generated_bindings {
    wasmtime::component::bindgen!({
        world: "tool-module",
        path: "wit/tool",
    });
}
use generated_bindings::{sakanacode, ToolModule};

pub const TOOL_MODULE_KIND: &str = "tool.wasm_module";
const TOOL_API_VERSION: Version = Version::new(1, 0, 0);

pub const AUTH_KIND_OAUTH2: &str = "oauth2";
pub const AUTH_KIND_API_KEY: &str = "api_key";

/// One `[[auth]]` table: a credential requirement this module declares.
///
/// Declarative only — the host never resolves the provider itself (the
/// module owns its auth logic); declaring at least one requirement is what
/// enables the `sakanacode:tool/auth` imports, and the declaration is the
/// consent/status surface (`which module holds credentials for what`).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WasmToolAuth {
    /// Logical credential source, e.g. `google-workspace`.
    pub provider: String,
    /// `oauth2` or `api_key`.
    pub kind: String,
    /// OAuth scopes the module will request; informational for `api_key`.
    #[serde(default)]
    pub scopes: Vec<String>,
    /// The module's own tools that manage this connection, so a frontend can
    /// offer connect/disconnect/status without knowing the module. The host
    /// only routes to them — the module still owns the whole auth flow.
    #[serde(default)]
    pub connect_tool: Option<String>,
    #[serde(default)]
    pub disconnect_tool: Option<String>,
    #[serde(default)]
    pub status_tool: Option<String>,
}

/// The `[[sidecar]]` table: a native helper this module drives through the
/// `sakanacode:tool/sidecar` imports. Declaring it is what enables those imports.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WasmToolSidecar {
    /// Bare file name of the helper binary (no path separators).
    pub binary: String,
    /// Fixed arguments the host passes on spawn.
    #[serde(default)]
    pub args: Vec<String>,
    /// Bounds a `call` that passes `timeout-ms = 0`.
    #[serde(default)]
    pub default_timeout_ms: Option<u32>,
    /// OS permissions the helper needs, so a settings UI can render labelled
    /// rows before the helper runs. The helper reports the granted ids in its
    /// status report's `granted_scopes`.
    #[serde(default)]
    pub os_permissions: Vec<SidecarOsPermission>,
}

/// One OS permission a sidecar helper needs (e.g. macOS Screen Recording).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SidecarOsPermission {
    /// Stable id the helper reports back when granted, e.g. `screen_recording`.
    pub id: String,
    /// Human name for the settings row, e.g. "Screen Recording".
    pub name: String,
    #[serde(default)]
    pub description: String,
}

/// One `[[services]]` table: a named surface of the module's account that the
/// user can turn on or off by itself.
///
/// Scopes live here rather than in the module so the manifest stays the single
/// declaration of what access is requested: the host passes the enabled
/// services' scopes to the connect tool, and the module owns only the protocol.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WasmToolService {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub description: String,
    /// Access this surface needs; the union across enabled services is what
    /// the account is asked to grant.
    #[serde(default)]
    pub scopes: Vec<String>,
    /// Tools that only register while this service is enabled. Tools listed by
    /// no service (connect/status/disconnect) are always available.
    #[serde(default)]
    pub tools: Vec<String>,
    #[serde(default = "default_true_service")]
    pub default_enabled: bool,
    /// Product this surface belongs to; services sharing one render as a
    /// single row with an access-level control instead of separate toggles.
    #[serde(default)]
    pub product: Option<String>,
    /// `read` or `write` — this surface's position in that level control.
    #[serde(default)]
    pub access: Option<String>,
}

const fn default_true_service() -> bool {
    true
}

/// Which declared auth tool to run for a module.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AuthAction {
    Connect,
    Disconnect,
    Status,
}

impl AuthAction {
    pub fn parse(value: &str) -> anyhow::Result<Self> {
        match value {
            "connect" => Ok(Self::Connect),
            "disconnect" => Ok(Self::Disconnect),
            "status" => Ok(Self::Status),
            other => bail!("unknown auth action {other:?}"),
        }
    }

    const fn tool_of(self, auth: &WasmToolAuth) -> &Option<String> {
        match self {
            Self::Connect => &auth.connect_tool,
            Self::Disconnect => &auth.disconnect_tool,
            Self::Status => &auth.status_tool,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WasmToolManifest {
    #[serde(flatten)]
    header: WasmManifestHeader,
    /// Human name for settings UIs. Falls back to `name` (an addressing key
    /// like `@std/gdrive-attachment`) when unset.
    #[serde(default)]
    pub display_name: Option<String>,
    /// The tool specs this component provides, one `[[tools]]` table each.
    /// `invoke` receives the spec's function name as its `tool-name`.
    #[serde(default)]
    pub tools: Vec<ToolSpec>,
    /// Credential requirements, one `[[auth]]` table each. Empty means the
    /// `sakanacode:tool/auth` imports are refused at runtime.
    #[serde(default)]
    pub auth: Vec<WasmToolAuth>,
    /// Independently enableable surfaces of one account, e.g. Drive and Docs
    /// of a Google Workspace login. A module without services exposes all its
    /// tools unconditionally.
    #[serde(default)]
    pub services: Vec<WasmToolService>,
    /// Declared tools the host application may run outside a turn, through
    /// [`run_host_tool`]; the model never sees them. What they are for is
    /// the host's business, described under `[host]`.
    #[serde(default)]
    pub host_tools: Vec<String>,
    /// The `[host]` table: free-form configuration for the host application,
    /// passed through the catalog untouched. Core never reads it.
    #[serde(default)]
    pub host: serde_json::Map<String, serde_json::Value>,
    /// The native helper this module drives, one `[[sidecar]]` table at most.
    /// Declaring it enables the `sakanacode:tool/sidecar` imports.
    #[serde(default)]
    pub sidecar: Vec<WasmToolSidecar>,
    /// Capabilities every tool may exercise beyond those its WASI links imply
    /// (network). Reach through a helper — host input, screen capture — has no
    /// link to derive it from, so it is declared here instead.
    #[serde(default)]
    pub capabilities: Vec<ToolCapability>,
    /// Whether this module is on unless the user disables it. Defaults to
    /// `true`; a module that hands over control of the host ships `false`.
    #[serde(default = "default_true_module")]
    pub default_enabled: bool,
}

const fn default_true_module() -> bool {
    true
}

impl WasmToolManifest {
    /// The declared sidecar helper, as the host runtime consumes it.
    pub(crate) fn sidecar_spec(&self) -> Option<sidecar_host::SidecarSpec> {
        self.sidecar.first().map(|s| sidecar_host::SidecarSpec {
            binary: s.binary.clone(),
            args: s.args.clone(),
            default_timeout_ms: s.default_timeout_ms,
        })
    }

    pub fn display_name(&self) -> &str {
        self.display_name.as_deref().unwrap_or_else(|| self.name())
    }

    /// Host tools must be declared tools.
    fn validate_host_tools(&self, declared: &BTreeSet<String>) -> Result<(), ManifestError> {
        self.host_tools
            .iter()
            .find(|name| !declared.contains(*name))
            .map_or(Ok(()), |name| {
                Err(ManifestError::InvalidToolDef {
                    reason: format!("host_tools names undeclared tool {name:?}"),
                })
            })
    }

    /// Tools that register regardless of which services are on — the
    /// connection controls, and everything in a module declaring no services.
    fn always_on_tools(&self) -> BTreeSet<String> {
        let claimed: BTreeSet<&str> = self
            .services
            .iter()
            .flat_map(|s| s.tools.iter().map(String::as_str))
            .collect();
        self.tools
            .iter()
            .map(|spec| spec.name().to_owned())
            .filter(|name| !claimed.contains(name.as_str()))
            .collect()
    }

    /// The tool specs to register given the services the user has enabled.
    pub fn active_tools(&self, enabled: &BTreeSet<String>) -> Vec<ToolSpec> {
        let mut allowed = self.always_on_tools();
        for service in self.services.iter().filter(|s| enabled.contains(&s.id)) {
            allowed.extend(service.tools.iter().cloned());
        }
        for host_only in &self.host_tools {
            allowed.remove(host_only);
        }
        self.tools
            .iter()
            .filter(|spec| allowed.contains(spec.name()))
            .cloned()
            .collect()
    }

    /// Scopes the account must grant to cover the enabled services.
    pub fn active_scopes(&self, enabled: &BTreeSet<String>) -> Vec<String> {
        let mut scopes: Vec<String> = self
            .services
            .iter()
            .filter(|s| enabled.contains(&s.id))
            .flat_map(|s| s.scopes.iter().cloned())
            .collect();
        if self.services.is_empty() {
            scopes.extend(self.auth.iter().flat_map(|a| a.scopes.iter().cloned()));
        }
        scopes.sort();
        scopes.dedup();
        scopes
    }

    /// Link-implied capabilities (network) unioned with the manifest's
    /// declared ones (host input, screen capture), deduplicated.
    pub fn declared_capabilities(&self) -> Vec<ToolCapability> {
        let mut caps = link_capabilities(self.links());
        for cap in &self.capabilities {
            if !caps.contains(cap) {
                caps.push(*cap);
            }
        }
        caps
    }

    pub fn default_enabled_services(&self) -> BTreeSet<String> {
        self.services
            .iter()
            .filter(|s| s.default_enabled)
            .map(|s| s.id.clone())
            .collect()
    }

    /// The tool implementing `action` for the first provider that declares
    /// one, with the provider it belongs to.
    pub fn auth_action_tool(&self, action: AuthAction) -> Option<(&str, &str)> {
        self.auth.iter().find_map(|auth| {
            action
                .tool_of(auth)
                .as_deref()
                .map(|tool| (auth.provider.as_str(), tool))
        })
    }

    /// At most one helper, named by a bare file name the host resolves in its
    /// own directory, with labelled OS permissions for the settings UI.
    fn validate_sidecar(&self) -> Result<(), ManifestError> {
        if self.sidecar.len() > 1 {
            return Err(ManifestError::InvalidToolDef {
                reason: "manifest declares more than one [[sidecar]]".to_owned(),
            });
        }
        let Some(sidecar) = self.sidecar.first() else {
            return Ok(());
        };
        if !is_bare_file_name(&sidecar.binary) {
            return Err(ManifestError::InvalidToolDef {
                reason: format!(
                    "manifest [[sidecar]] binary must be a bare file name, found {:?}",
                    sidecar.binary
                ),
            });
        }
        for permission in &sidecar.os_permissions {
            if permission.id.is_empty() || permission.name.is_empty() {
                return Err(ManifestError::InvalidToolDef {
                    reason: "manifest [[sidecar.os_permissions]] needs a non-empty id and name"
                        .to_owned(),
                });
            }
        }
        Ok(())
    }

    fn validate_api(&self) -> Result<(), ManifestError> {
        if self.header().kind() != TOOL_MODULE_KIND {
            return Err(ManifestError::WrongKind {
                actual: self.header().kind().to_owned(),
                expected: TOOL_MODULE_KIND.to_owned(),
            });
        }
        if self.api_version() != &TOOL_API_VERSION {
            return Err(ManifestError::WrongApiVersion {
                actual: self.api_version().clone(),
                expected: TOOL_API_VERSION.to_string(),
            });
        }
        Ok(())
    }
}

impl WasmManifest for WasmToolManifest {
    fn header(&self) -> &WasmManifestHeader {
        &self.header
    }

    fn header_mut(&mut self) -> &mut WasmManifestHeader {
        &mut self.header
    }

    fn validate(&self) -> Result<(), ManifestError> {
        self.header().validate()?;
        self.validate_api()?;
        if self.tools.is_empty() {
            return Err(ManifestError::InvalidToolDef {
                reason: "no tool declared".to_owned(),
            });
        }
        let mut seen = BTreeSet::new();
        for spec in &self.tools {
            if spec.name().is_empty() {
                return Err(ManifestError::InvalidToolDef {
                    reason: "a tool with an empty name".to_owned(),
                });
            }
            if !seen.insert(spec.name().to_owned()) {
                return Err(ManifestError::InvalidToolDef {
                    reason: format!("duplicate tool name: {:?}", spec.name()),
                });
            }
        }
        self.validate_host_tools(&seen)?;

        let mut providers = BTreeSet::new();
        for auth in &self.auth {
            if auth.provider.is_empty() {
                return Err(ManifestError::InvalidToolDef {
                    reason: "manifest [[auth]] is missing a non-empty provider".to_owned(),
                });
            }
            if auth.kind != AUTH_KIND_OAUTH2 && auth.kind != AUTH_KIND_API_KEY {
                return Err(ManifestError::InvalidToolDef {
                    reason: format!(
                        "manifest [[auth]] kind must be {AUTH_KIND_OAUTH2:?} or \
                     {AUTH_KIND_API_KEY:?}, found {:?}",
                        auth.kind
                    ),
                });
            }
            if !providers.insert(auth.provider.clone()) {
                return Err(ManifestError::InvalidToolDef {
                    reason: format!("manifest lists duplicate auth provider {:?}", auth.provider),
                });
            }
            for declared in [&auth.connect_tool, &auth.disconnect_tool, &auth.status_tool]
                .into_iter()
                .flatten()
            {
                if !seen.contains(declared) {
                    return Err(ManifestError::InvalidToolDef {
                        reason: format!("manifest [[auth]] names unknown tool {declared:?}"),
                    });
                }
            }
        }

        let mut service_ids = BTreeSet::new();
        let mut claimed_tools = BTreeSet::new();
        for service in &self.services {
            if service.id.is_empty() {
                return Err(ManifestError::InvalidToolDef {
                    reason: "manifest [[services]] is missing a non-empty id".to_owned(),
                });
            }
            if !service_ids.insert(service.id.clone()) {
                return Err(ManifestError::InvalidToolDef {
                    reason: format!("manifest lists duplicate service id {:?}", service.id),
                });
            }
            if let Some(access) = &service.access {
                if access != "read" && access != "write" {
                    return Err(ManifestError::InvalidToolDef {
                        reason: format!(
                            "manifest service {:?} access must be \"read\" or \"write\", \
                         found {access:?}",
                            service.id
                        ),
                    });
                }
            }
            for tool in &service.tools {
                if !seen.contains(tool) {
                    return Err(ManifestError::InvalidToolDef {
                        reason: format!(
                            "manifest service {:?} names unknown tool {tool:?}",
                            service.id
                        ),
                    });
                }
                if !claimed_tools.insert(tool.clone()) {
                    return Err(ManifestError::InvalidToolDef {
                        reason: format!("tool {tool:?} is claimed by more than one service",),
                    });
                }
            }
        }

        self.validate_sidecar()?;

        Ok(())
    }
}

struct HostState {
    module_id: String,
    parameters_json: String,
    /// Whether the manifest declares any `[[auth]]` requirement — the gate
    /// on every `sakanacode:tool/auth` import.
    auth_declared: bool,
    /// The manifest's `[[sidecar]]` helper: the gate on every
    /// `sakanacode:tool/sidecar` import, and what those imports drive.
    sidecar: Option<sidecar_host::SidecarSpec>,
    /// Qualified lock names this invocation holds, force-released on drop
    /// so a trapped or timed-out module can never wedge a lock.
    held_locks: BTreeSet<String>,
    wasi_resources: WasiResources,
    limits: StoreLimits,
    /// The session write policy, for the `replace-file` host import. `None`
    /// (a call outside the tool-dispatch path) denies every replace: the
    /// safe failure.
    policy: Option<Policy>,
    /// Paths this invocation wrote, so `remove-file` can refuse to delete
    /// one of them under another name.
    written: Vec<String>,
}

impl HostState {
    /// The session policy. None (a call off the tool-dispatch path) denies.
    fn write_policy(&self, path: &str) -> Result<&Policy, String> {
        self.policy
            .as_ref()
            .ok_or_else(|| format!("denied: writing {path} is not allowed by the policy"))
    }

    fn write_file(&mut self, path: String, content: &[u8]) -> Result<(), String> {
        self.write_policy(&path)?
            .confined_write(&native_separators(&path), content)
            .map_err(|e| format!("{e:#}"))?;
        self.written.push(path);
        Ok(())
    }

    fn auth_gate(&self) -> Result<(), String> {
        if self.auth_declared {
            Ok(())
        } else {
            Err("module manifest declares no [[auth]]; auth imports are disabled".to_owned())
        }
    }

    fn sidecar_gate(&self) -> Result<&sidecar_host::SidecarSpec, String> {
        self.sidecar.as_ref().ok_or_else(|| {
            "module manifest declares no [[sidecar]]; sidecar imports are disabled".to_owned()
        })
    }
}

impl Drop for HostState {
    fn drop(&mut self) {
        for lock in &self.held_locks {
            auth_host::lock_release(lock);
        }
    }
}

impl sakanacode::tool::host::Host for HostState {
    fn log(&mut self, level: String, message: String) {
        wasm_module_log(&self.module_id, &level, &message);
    }

    fn parameters(&mut self) -> String {
        self.parameters_json.clone()
    }

    /// Atomic, permission-preserving file replacement on the module's
    /// behalf. WASI preview 1 has no chmod, so a module cannot both replace
    /// a file atomically and keep its mode; the host can. Confined to the
    /// session's writable roots by [`Policy::confined_write`].
    fn replace_file(&mut self, path: String, content: String) -> Result<(), String> {
        self.write_file(path, content.as_bytes())
    }

    /// File removal on the module's behalf, confined the same way as
    /// `replace-file` so deletion is policy-checked host-side too.
    ///
    /// A move writes its destination, then removes its source. Where the
    /// two are one file under different names, the removal would delete
    /// what the call just wrote, so it is refused.
    fn remove_file(&mut self, path: String) -> Result<(), String> {
        let policy = self.write_policy(&path)?;
        let removed = native_separators(&path);
        let alias = |written: &&String| {
            **written != path && policy.removal_hits_write(&removed, &native_separators(written))
        };
        if let Some(written) = self.written.iter().find(alias) {
            return Err(format!(
                "cannot remove {path}: it is the file this call wrote as {written}"
            ));
        }
        policy
            .confined_remove(&removed)
            .map_err(|e| format!("{e:#}"))
    }

    fn replace_binary_file(&mut self, path: String, content: Vec<u8>) -> Result<(), String> {
        self.write_file(path, &content)
    }
}

impl sakanacode::tool::sidecar::Host for HostState {
    fn start(&mut self) -> Result<(), String> {
        let spec = self.sidecar_gate()?.clone();
        sidecar_host::start(&self.module_id, &spec)
    }

    fn call(&mut self, request: String, timeout_ms: u32) -> Result<String, String> {
        let spec = self.sidecar_gate()?.clone();
        sidecar_host::call(&self.module_id, &spec, &request, timeout_ms)
    }

    fn notify(&mut self, message: String) -> Result<(), String> {
        let spec = self.sidecar_gate()?.clone();
        sidecar_host::notify(&self.module_id, &spec, &message)
    }

    fn stop(&mut self) {
        if self.sidecar.is_some() {
            sidecar_host::stop(&self.module_id);
        }
    }
}

impl sakanacode::tool::auth::Host for HostState {
    fn credentials_get(&mut self, key: String) -> Option<String> {
        self.auth_gate().ok()?;
        crate::credentials::get(&self.module_id, &key)
    }

    fn credentials_set(&mut self, key: String, value: String) -> Result<(), String> {
        self.auth_gate()?;
        if value.len() > MAX_CREDENTIAL_BYTES {
            return Err(format!(
                "credential blob {}B exceeds limit {}B",
                value.len(),
                MAX_CREDENTIAL_BYTES
            ));
        }
        crate::credentials::set(&self.module_id, &key, &value)
            .map(|_| ())
            .map_err(|e| format!("{e:#}"))
    }

    fn credentials_delete(&mut self, key: String) -> Result<bool, String> {
        self.auth_gate()?;
        crate::credentials::delete(&self.module_id, &key).map_err(|e| format!("{e:#}"))
    }

    fn authorize_interactive(
        &mut self,
        auth_url_template: String,
    ) -> Result<sakanacode::tool::auth::AuthorizationResponse, String> {
        self.auth_gate()?;
        auth_host::authorize_interactive(&self.module_id, &auth_url_template).map(
            |(redirect_uri, query)| sakanacode::tool::auth::AuthorizationResponse {
                redirect_uri,
                query,
            },
        )
    }

    fn lock_acquire(&mut self, name: String) -> Result<(), String> {
        self.auth_gate()?;
        let qualified = format!("{}/{name}", self.module_id);
        auth_host::lock_acquire(&qualified)?;
        self.held_locks.insert(qualified);
        Ok(())
    }

    fn lock_release(&mut self, name: String) {
        let qualified = format!("{}/{name}", self.module_id);
        if self.held_locks.remove(&qualified) {
            auth_host::lock_release(&qualified);
        }
    }
}

default_wasi_view_impls!(HostState);

/// Map a module's declared links to its declared capabilities.
///
/// A wasm tool runs in the sandbox and cannot drive host UI automation, so no
/// host-control capability is ever derived; a module linking WASI networking
/// declares network access. Per-tool manifest declarations can refine this
/// later.
fn link_capabilities(links: &WasmLinkConfig) -> Vec<ToolCapability> {
    let mut caps = Vec::new();
    if links.wasi_http || links.wasi_network {
        caps.push(ToolCapability::Network);
    }
    caps
}

/// A tool component compiled into the `sakanacode-core` binary by `build.rs`.
///
/// The tool-kind counterpart of the embedded middleware modules.
#[derive(Debug)]
pub struct EmbeddedToolModule {
    pub manifest_toml: &'static str,
    pub wasm: &'static [u8],
}

pub struct WasmTool {
    manifest: WasmToolManifest,
    component: Component,
    linker: Arc<Linker<HostState>>,
}

impl WasmTool {
    pub fn load(manifest: WasmToolManifest) -> anyhow::Result<Self> {
        let component = load_wasm_component(&manifest)?;
        let linker = build_default_linker!(ToolModule, manifest.links())?;
        Ok(Self {
            manifest,
            component,
            linker: linker.into(),
        })
    }

    /// Load a component embedded in the binary; the manifest `source` field
    /// is present but unused.
    pub fn load_embedded(embedded: &EmbeddedToolModule) -> anyhow::Result<Self> {
        let manifest = WasmToolManifest::from_toml_str(embedded.manifest_toml)?;
        let component = load_embedded_wasm_component(embedded.wasm)?;
        let linker = build_default_linker!(ToolModule, manifest.links())?;
        Ok(Self {
            manifest,
            component,
            linker: linker.into(),
        })
    }

    /// Get tools in this WASM module as pairs of `ToolSpec` and `ToolImpl`.
    ///
    /// One registry entry per tool spec, whichever services are on. Reads
    /// only validated manifest data — the component is not instantiated.
    /// Whether the model sees a tool is decided per call by `Self::is_offered`.
    pub fn registrations(self: &Arc<Self>) -> Vec<(ToolSpec, Arc<ToolImpl>)> {
        self.manifest
            .tools
            .iter()
            .map(|spec| {
                let tool_name = spec.name().to_owned();
                let tool_impl = ToolImpl::from_wasm_tool(Arc::clone(self), tool_name);
                (spec.clone(), tool_impl)
            })
            .collect()
    }

    /// Whether the model may see and call `tool_name` with `services` on.
    ///
    /// Services the user turned off keep their tools out of the model's
    /// context entirely, and host-only tools are never offered.
    pub(crate) fn is_offered(&self, tool_name: &str, services: &ToolServiceActivation) -> bool {
        let enabled = services.enabled_for(
            self.manifest.name(),
            &self.manifest.default_enabled_services(),
        );
        self.manifest
            .active_tools(&enabled)
            .iter()
            .any(|spec| spec.name() == tool_name)
    }

    /// Capabilities shared by every tool in this module: link-implied
    /// (network) unioned with the manifest's declared ones.
    pub fn manifest_capabilities(&self) -> Vec<ToolCapability> {
        self.manifest.declared_capabilities()
    }

    pub(crate) fn invoke(&self, tool_name: &str, args_json: &str) -> anyhow::Result<ToolOutput> {
        self.invoke_with_preopens(tool_name, args_json, &[], None)
    }

    pub(crate) fn invoke_with_preopens(
        &self,
        tool_name: &str,
        args_json: &str,
        preopens: &[Preopen],
        policy: Option<Policy>,
    ) -> anyhow::Result<ToolOutput> {
        let raw = self.call(preopens, policy, |rt, store| {
            rt.call_invoke(store, tool_name, args_json)
        })?;
        let max_output_bytes = self
            .manifest
            .limits()
            .max_output_bytes
            .unwrap_or(DEFAULT_MAX_OUTPUT_BYTES);
        if raw.len() as u64 > max_output_bytes {
            bail!(
                "module output {}B exceeds limit {}B",
                raw.len(),
                max_output_bytes
            );
        }
        serde_json::from_str(&raw).context("module returned invalid JSON")
    }

    fn call<R>(
        &self,
        preopens: &[Preopen],
        policy: Option<Policy>,
        f: impl FnOnce(&ToolModule, &mut Store<HostState>) -> wasmtime::Result<R>,
    ) -> anyhow::Result<R> {
        let limits = store_limits(
            self.manifest
                .limits()
                .memory_mb
                .unwrap_or(DEFAULT_MEMORY_MB),
        );
        let mut store = Store::new(
            &shared_engine(),
            HostState {
                module_id: self.manifest.name().to_owned(),
                parameters_json: serde_json::to_string(self.manifest.parameters())
                    .expect("non serializable value found in `parameters`."),
                auth_declared: !self.manifest.auth.is_empty(),
                sidecar: self.manifest.sidecar_spec(),
                held_locks: BTreeSet::new(),
                wasi_resources: WasiResources::with_preopens(self.manifest.links(), preopens),
                limits,
                policy,
                written: Vec::new(),
            },
        );
        store.limiter(|s| &mut s.limits);

        let result = run_wasm_with_deadline(
            &mut store,
            self.manifest
                .limits()
                .timeout_ms
                .unwrap_or(DEFAULT_TIMEOUT_MS),
            |store| {
                let instance = ToolModule::instantiate(&mut *store, &self.component, &self.linker);
                match instance {
                    Ok(rt) => f(&rt, store),
                    Err(e) => Err(e),
                }
            },
        );

        result.map_err(map_trap)
    }
}

impl std::fmt::Debug for WasmTool {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WasmTool")
            .field("manifest", &self.manifest)
            .finish()
    }
}

fn map_trap(err: wasmtime::Error) -> anyhow::Error {
    if let Some(trap) = err.downcast_ref::<wasmtime::Trap>() {
        if *trap == wasmtime::Trap::Interrupt {
            return anyhow::anyhow!("module timed out");
        }
    }
    anyhow::anyhow!("module trap: {err:#}")
}

pub async fn invoke_wasm_tool(
    module: Arc<WasmTool>,
    tool_name: String,
    tool_args: ToolArgs,
) -> anyhow::Result<ToolOutput> {
    let mut args = tool_args.args().clone();
    let preopens = if module.manifest.links().wasi {
        let preopens = policy_preopens(tool_args.policy(), tool_args.cwd());
        if let serde_json::Value::Object(map) = &mut args {
            map.insert(
                "_ctx".to_owned(),
                serde_json::json!({
                    "cwd": tool_args.cwd().display().to_string(),
                    "writable_roots": preopens
                        .iter()
                        .filter(|p| p.writable)
                        .map(|p| p.path.display().to_string())
                        .collect::<Vec<_>>(),
                }),
            );
        }
        preopens
    } else {
        Vec::new()
    };
    let args_json = serde_json::to_string(&args).context("serialize tool arguments")?;
    let cancel = tool_args.cancel().clone();
    let policy = tool_args.policy().clone();
    let stopped = cancel.clone();
    let mut task = tokio::task::spawn_blocking(move || {
        // A queued job outlives an aborted caller: one cancelled before a
        // worker picked it up must not run at all.
        if stopped.is_cancelled() {
            anyhow::bail!("cancelled");
        }
        module.invoke_with_preopens(&tool_name, &args_json, &preopens, Some(policy))
    });
    tokio::select! {
        _ = cancel.cancelled() => {
            // A blocking task cannot be aborted, and the store's epoch
            // deadline cannot be tripped from another thread without aging
            // every other store on the shared engine. So cancellation waits
            // the component out (bounded by its own deadline): reporting
            // "cancelled" while a writer may still land a file would hand the
            // session a result the disk then contradicts.
            let _ = (&mut task).await;
            anyhow::bail!("cancelled")
        }
        joined = &mut task => joined.context("join wasm tool worker")?,
    }
}

/// Map the session [`Policy`] onto sandbox mounts for a WASI-linked tool module.
fn policy_preopens(policy: &Policy, _cwd: &Path) -> Vec<Preopen> {
    policy
        .write_mounts()
        .into_iter()
        .map(|(path, writable)| Preopen { path, writable })
        .collect()
}

/// One wasm tool module found on disk, before instantiation.
///
/// Discovery is separate from registration so the tools catalog can list
/// every module — including one whose manifest is broken — without compiling
/// a single component. A module with an unreadable manifest is *reported*
/// with its error rather than dropped, so a typo shows up in the UI instead
/// of only in a log line.
#[derive(Debug)]
pub struct DiscoveredWasmToolModule {
    pub manifest_path: PathBuf,
    pub manifest: Result<WasmToolManifest, String>,
}

impl DiscoveredWasmToolModule {
    fn at(manifest_path: PathBuf) -> Self {
        let manifest = WasmToolManifest::load_toml(&manifest_path).map_err(|e| format!("{e:#}"));
        Self {
            manifest_path,
            manifest,
        }
    }
}

/// Directories holding bundled or externally-installed tool modules, each a
/// parent of per-module manifest directories.
fn std_tool_dirs() -> Vec<PathBuf> {
    std::env::var_os(ENV_STD_TOOLS_DIR)
        .map_or_default(|value| std::env::split_paths(&value).collect())
}

/// The optional copy-only tool installation directory:
/// `<config dir>/ai.sakana.sakanacode/wasm_tools`. New installations can
/// register their manifest path in the user config instead.
fn wasm_tools_dir() -> PathBuf {
    let mut tools_dir = if cfg!(test) {
        std::env::temp_dir()
    } else {
        dirs::config_dir().unwrap_or_else(|| {
            dirs::home_dir().unwrap_or_else(|| {
                std::env::current_dir().expect("cannot access the current directory.")
            })
        })
    };
    tools_dir.push("ai.sakana.sakanacode");
    tools_dir.push("wasm_tools");
    tools_dir
}

/// Every installed wasm tool module, before instantiation.
///
/// The legacy directory's modules come first, then the manifests listed in
/// `[runtime.wasm_tools]` of the user config. Later entries win on a name
/// clash at registration, so the configured manifests come last.
pub fn discover_wasm_tool_modules() -> Vec<DiscoveredWasmToolModule> {
    let mut found = Vec::new();

    for dir in std_tool_dirs() {
        let Ok(reader) = dir.read_dir() else {
            continue;
        };
        let mut manifests: Vec<PathBuf> = reader
            .flatten()
            .map(|entry| entry.path().join("manifest.toml"))
            .filter(|manifest| manifest.is_file())
            .collect();
        manifests.sort();
        found.extend(manifests.into_iter().map(DiscoveredWasmToolModule::at));
    }

    if let Ok(reader) = wasm_tools_dir().read_dir() {
        for entry in reader.flatten() {
            let base_path = entry.path();
            let manifest_path = base_path.join("manifest.toml");
            if base_path.is_dir() && manifest_path.is_file() {
                found.push(DiscoveredWasmToolModule::at(manifest_path));
            }
        }
    }

    if let (Some(config_path), Some(base_dir)) = (global_config_path(), global_config_dir()) {
        match UserWasmToolsConfig::load(&config_path) {
            Ok(config) => {
                for manifest_path in config.resolved_manifests(&base_dir) {
                    found.push(DiscoveredWasmToolModule::at(manifest_path));
                }
            }
            Err(e) => log::warn!("user wasm tool config: {e}"),
        }
    }

    found
}

/// Register every embedded and discovered wasm tool module, enabled or not.
///
/// A wasm module's id is its manifest `name`; the user toggles it by id under
/// `[runtime.tool_activation]`, the same knob that gates builtin modules. A
/// module whose manifest fails to load or whose component fails to compile is
/// skipped with a warning; the catalog still lists it with the error.
pub fn register_wasm_tools(r: &mut ToolRegistry) {
    for embedded in crate::std_modules::TOOLS {
        match WasmTool::load_embedded(embedded) {
            Ok(tool) => register_module_tools(r, Arc::new(tool)),
            Err(e) => log::warn!("skipping embedded wasm tool module: {e:#}"),
        }
    }
    for discovered in discover_wasm_tool_modules() {
        let manifest = match discovered.manifest {
            Ok(manifest) => manifest,
            Err(e) => {
                log::warn!(
                    "skipping wasm tool module {}: {e}",
                    discovered.manifest_path.display()
                );
                continue;
            }
        };
        match WasmTool::load(manifest) {
            Ok(tool) => register_module_tools(r, Arc::new(tool)),
            Err(e) => log::warn!(
                "skipping wasm tool module {}: {e:#}",
                discovered.manifest_path.display()
            ),
        }
    }
}

/// Register every tool of one compiled module under the module's id.
fn register_module_tools(r: &mut ToolRegistry, tool: Arc<WasmTool>) {
    let mut caps = tool.manifest_capabilities();
    if tool.manifest.links().wasi {
        caps.push(ToolCapability::FsRead);
        caps.push(ToolCapability::FsWrite);
    }
    let module = Arc::new(ModuleSpec::new(
        tool.manifest.name(),
        tool.manifest.display_name(),
        tool.manifest.description(),
        tool.manifest.default_enabled,
    ));
    for (spec, tool_impl) in tool.registrations() {
        r.register(&module, spec, tool_impl, caps.clone());
    }
}

/// Compile the discovered module with this id, ready to invoke.
///
/// # Errors
/// When no module has that id, its manifest is broken, or it fails to compile.
fn load_tool_module_by_id(id: &str) -> anyhow::Result<WasmTool> {
    for embedded in crate::std_modules::TOOLS {
        let manifest = WasmToolManifest::from_toml_str(embedded.manifest_toml)?;
        if manifest.name() == id {
            return WasmTool::load_embedded(embedded);
        }
    }
    let discovered = discover_wasm_tool_modules()
        .into_iter()
        .find(|module| {
            module
                .manifest
                .as_ref()
                .is_ok_and(|manifest| manifest.name() == id)
        })
        .with_context(|| format!("no tool module with id {id:?}"))?;
    let manifest = discovered
        .manifest
        .map_err(|e| anyhow::anyhow!("tool module {id:?} has a broken manifest: {e}"))?;
    WasmTool::load(manifest)
}

/// Run a module's declared connect/disconnect/status tool and return its
/// text output. The host only routes: the module owns the auth flow.
///
/// # Errors
/// When the module is unknown, declares no tool for `action`, or the
/// invocation traps.
/// The services this plugin currently has on: the user's stored choices over
/// the manifest's defaults.
pub fn enabled_services(manifest: &WasmToolManifest) -> BTreeSet<String> {
    crate::project_config::ToolServiceActivation::load_global()
        .enabled_for(manifest.name(), &manifest.default_enabled_services())
}

/// Turn one service on or off and persist the choice.
///
/// # Errors
/// When the user config cannot be read or written.
pub fn set_service_enabled(module_id: &str, service: &str, enabled: bool) -> anyhow::Result<()> {
    let path = crate::project_config::global_config_path()
        .context("no home directory for the user config")?;
    let mut cfg = crate::project_config::ToolServiceActivation::load(&path)
        .map_err(|e| anyhow::anyhow!("{e:?}"))?;
    cfg.set(module_id, service, enabled);
    cfg.save(&path).map_err(|e| anyhow::anyhow!("{e:?}"))
}

/// What one connect should ask the provider for.
///
/// `append`: widen the existing grant — only the not-yet-covered scopes are
/// sent, and `include_granted_scopes` merges them into what is already held,
/// so the consent screen names only the addition. `replace`: the user removed
/// access and the provider has no partial revoke, so the module must revoke
/// the old grant and re-authorize exactly the full desired set. A first
/// connect and a no-change reconnect are both a plain `append` of everything.
fn connect_request(
    manifest: &WasmToolManifest,
    enabled: &BTreeSet<String>,
    granted: &BTreeSet<String>,
) -> (&'static str, Vec<String>) {
    let all = manifest.active_scopes(enabled);
    if granted.is_empty() {
        return ("append", all);
    }
    let desired: BTreeSet<&str> = all.iter().map(String::as_str).collect();
    let covered: BTreeSet<String> = manifest.active_scopes(granted).into_iter().collect();
    if covered
        .iter()
        .any(|scope| !desired.contains(scope.as_str()))
    {
        return ("replace", all);
    }
    let delta: Vec<String> = all
        .iter()
        .filter(|scope| !covered.contains(scope.as_str()))
        .cloned()
        .collect();
    if delta.is_empty() {
        ("append", all)
    } else {
        ("append", delta)
    }
}

/// What an auth tool reported, parsed from its output.
///
/// The structured form is a JSON object with any of `connected` (bool),
/// `granted_scopes` (provider-level strings the host maps onto services via
/// the manifest), and `detail` (the module's own words, shown verbatim).
/// Plain prose remains valid: it parses as `detail` alone, with the facts
/// unknown — so modules that predate the structured form keep working.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct AuthReport {
    #[serde(default)]
    pub connected: Option<bool>,
    #[serde(default)]
    pub granted_scopes: Option<Vec<String>>,
    #[serde(default)]
    pub detail: Option<String>,
    /// Anything else the module reports for the host application (what a
    /// provider-hosted picker returned, say). Core passes it through.
    #[serde(default)]
    pub data: Option<serde_json::Value>,
}

impl AuthReport {
    fn parse(output: &str) -> Self {
        serde_json::from_str(output).unwrap_or_else(|_| Self {
            connected: None,
            granted_scopes: None,
            detail: Some(output.to_owned()),
            data: None,
        })
    }

    /// The human-facing sentence, whatever form the module answered in.
    pub fn detail(&self) -> &str {
        self.detail.as_deref().unwrap_or_default()
    }
}

/// Services whose declared scopes are fully covered by `granted` — the
/// manifest-driven translation from provider vocabulary to service ids. A
/// service declaring no scopes needs no grant, so it counts as covered
/// while enabled.
fn services_covered(
    manifest: &WasmToolManifest,
    granted: &[String],
    enabled: &BTreeSet<String>,
) -> BTreeSet<String> {
    let granted: BTreeSet<&str> = granted.iter().map(String::as_str).collect();
    manifest
        .services
        .iter()
        .filter(|service| {
            if service.scopes.is_empty() {
                enabled.contains(&service.id)
            } else {
                service
                    .scopes
                    .iter()
                    .all(|scope| granted.contains(scope.as_str()))
            }
        })
        .map(|service| service.id.clone())
        .collect()
}

/// Run one of a module's `host_tools` for the host application, outside
/// any turn.
///
/// With `writable_dir`, that directory (created first) is the module's one
/// writable mount, announced in `_ctx` like a session's workspace; without
/// it the call reaches only the network and the module's vault.
///
/// # Errors
/// When the module is unknown, `tool` is not in its `host_tools`, the
/// directory cannot be created, or the module traps.
pub fn run_host_tool(
    module_id: &str,
    tool: &str,
    args: &serde_json::Value,
    writable_dir: Option<&Path>,
) -> anyhow::Result<ToolOutput> {
    let module = load_tool_module_by_id(module_id)?;
    if !module.manifest.host_tools.iter().any(|t| t == tool) {
        bail!("tool {tool:?} of module {module_id:?} is not a host tool");
    }
    let Some(dir) = writable_dir else {
        return module.invoke(tool, &args.to_string());
    };
    std::fs::create_dir_all(dir).with_context(|| format!("create {}", dir.display()))?;
    let dir = dir
        .canonicalize()
        .context("resolve the writable directory")?;
    let root = dir.display().to_string();
    let mut args = args.clone();
    if let Some(object) = args.as_object_mut() {
        object.insert(
            "_ctx".to_owned(),
            serde_json::json!({ "cwd": root, "writable_roots": [root] }),
        );
    }
    let preopens = [Preopen {
        path: dir.clone(),
        writable: true,
    }];
    module.invoke_with_preopens(
        tool,
        &args.to_string(),
        &preopens,
        Some(Policy::workspace_write([dir])),
    )
}

/// Run a plugin's declared connect/disconnect/status tool.
///
/// Connect carries the enabled services and the scopes still needing consent
/// (see [`connect_scopes`]), so the manifest stays the single declaration of
/// what access is requested and the module owns only the protocol. The
/// grants record prefers what the module *reports* as granted (the provider
/// may grant less than asked) and falls back to the enabled set for modules
/// that report nothing.
///
/// # Errors
/// When the module is unknown, declares no tool for `action`, traps, or
/// reports failure (the failure detail becomes the error).
pub fn run_auth_action(module_id: &str, action: AuthAction) -> anyhow::Result<AuthReport> {
    let module = load_tool_module_by_id(module_id)?;
    let (_, tool) = module
        .manifest
        .auth_action_tool(action)
        .with_context(|| format!("module {module_id:?} declares no tool for {action:?}"))?;
    let enabled = enabled_services(&module.manifest);
    let args = if action == AuthAction::Connect {
        let granted = granted_services(&module.manifest);
        let (mode, scopes) = connect_request(&module.manifest, &enabled, &granted);
        serde_json::json!({
            "services": enabled.iter().collect::<Vec<_>>(),
            "scopes": scopes,
            "mode": mode,
        })
        .to_string()
    } else {
        "{}".to_owned()
    };
    let output = module.invoke(tool, &args)?;
    if output.exit_code.is_some_and(|code| code != 0) {
        anyhow::bail!("{}", output.output);
    }
    let report = AuthReport::parse(&output.output);
    // Best-effort: a config write must not fail the auth action itself.
    match action {
        AuthAction::Connect => {
            let granted = report.granted_scopes.as_ref().map_or_else(
                || enabled.clone(),
                |scopes| services_covered(&module.manifest, scopes, &enabled),
            );
            record_grants(module_id, &granted);
        }
        AuthAction::Disconnect => record_grants(module_id, &BTreeSet::new()),
        AuthAction::Status => {}
    }
    Ok(report)
}

/// Persist the granted-service set for `module_id`; empty clears the record.
fn record_grants(module_id: &str, granted: &BTreeSet<String>) {
    let Some(path) = global_config_path() else {
        return;
    };
    let mut grants = match ToolServiceGrants::load(&path) {
        Ok(grants) => grants,
        Err(e) => {
            log::warn!("tool service grants: {e}");
            return;
        }
    };
    if granted.is_empty() {
        grants.modules.remove(module_id);
    } else {
        grants
            .modules
            .insert(module_id.to_owned(), granted.iter().cloned().collect());
    }
    if let Err(e) = grants.save(&path) {
        log::warn!("tool service grants: {e}");
    }
}

/// Services covered by the module's current connection. A module that
/// declares no `[[auth]]` needs no grant, so everything reads as granted.
pub fn granted_services(manifest: &WasmToolManifest) -> BTreeSet<String> {
    if manifest.auth.is_empty() {
        // Nothing to grant: mirror the enabled set so enabled == granted
        // always holds and no pending state can appear.
        return enabled_services(manifest);
    }
    ToolServiceGrants::load_global()
        .modules
        .get(manifest.name())
        .map_or_default(|ids| ids.iter().cloned().collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::path::PathBuf;

    use tokio_util::sync::CancellationToken;
    use wiremock::matchers::{method, path, query_param};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use crate::agent::AgentState;
    use crate::client::LlmClient;
    use crate::policy::Policy;

    /// A tool response always carries `output`, a question or not.
    #[test]
    fn a_tool_response_needs_an_output() {
        let question = serde_json::json!({
            "question": { "title": "Run?", "options": [{ "id": "yes", "label": "Yes" }] }
        });
        let parse = |response: serde_json::Value| serde_json::from_value::<ToolOutput>(response);
        assert!(parse(serde_json::json!({ "approval": question })).is_err());
        let asked = parse(serde_json::json!({ "output": "", "approval": question })).unwrap();
        assert!(asked.approval.is_some());
    }

    #[test]
    fn binary_write_preserves_bytes_and_enforces_write_policy() {
        use sakanacode::tool::host::Host as _;
        let root = tempfile::tempdir().unwrap();
        let ws = root.path().join("workspace");
        let outside = root.path().join("outside");
        std::fs::create_dir_all(&ws).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        let mut host = HostState {
            module_id: "test".into(),
            auth_declared: false,
            sidecar: None,
            held_locks: BTreeSet::new(),
            wasi_resources: WasiResources::with_preopens(&WasmLinkConfig::default(), &[]),
            limits: store_limits(16),
            policy: Some(Policy::workspace_write([ws.clone()])),
            parameters_json: String::new(),
            written: Vec::new(),
        };
        let bytes = vec![0, 255, 128, 13, 10];
        let path = ws.join("screenshots/nested/page.png");
        host.replace_binary_file(path.display().to_string(), bytes.clone())
            .unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), bytes);
        for denied in [
            outside.join("page.png"),
            ws.join(".git/hooks/page.png"),
            PathBuf::from("relative.png"),
        ] {
            assert!(host
                .replace_binary_file(denied.display().to_string(), bytes.clone())
                .is_err());
        }
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&outside, ws.join("escape")).unwrap();
            assert!(host
                .replace_binary_file(
                    ws.join("escape/page.png").display().to_string(),
                    bytes.clone()
                )
                .is_err());
            assert!(!outside.join("page.png").exists());
        }
        // A canonical root is verbatim, and a module spells it with `/`.
        #[cfg(windows)]
        {
            let ws = ws.canonicalize().unwrap();
            host.policy = Some(Policy::workspace_write([ws.clone()]));
            let spelled = ws.join("verbatim.png").display().to_string();
            host.replace_binary_file(spelled.replace('\\', "/"), bytes.clone())
                .unwrap();
            assert_eq!(std::fs::read(ws.join("verbatim.png")).unwrap(), bytes);
        }
        host.policy = None;
        assert!(host
            .replace_binary_file(path.display().to_string(), bytes)
            .is_err());
    }

    /// The `remove-file` host import is the policy's second check on module
    /// deletions: a relative path, a path outside the workspace, and a
    /// protected subpath inside it are all denied with the model-facing
    /// wording, and only an in-scope file is actually removed.
    #[cfg(unix)]
    #[test]
    fn remove_file_import_is_policy_checked() {
        let base = std::env::temp_dir().join(format!("sakanacode_remove_{}", std::process::id()));
        let ws = base.join("ws");
        let outside = base.join("outside");
        std::fs::create_dir_all(ws.join(".git/hooks")).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        let mut host = HostState {
            module_id: "test".to_owned(),
            auth_declared: false,
            sidecar: None,
            held_locks: BTreeSet::new(),
            wasi_resources: WasiResources::with_preopens(&WasmLinkConfig::default(), &[]),
            limits: store_limits(16),
            policy: Some(Policy::workspace_write([ws.clone()])),
            parameters_json: String::new(),
            written: Vec::new(),
        };
        use sakanacode::tool::host::Host as _;

        let denied = |result: Result<(), String>, path: &str| {
            assert_eq!(
                result.unwrap_err(),
                format!("denied: writing {path} is not allowed by the policy")
            );
        };
        // Lexical denials: relative, outside the workspace, and a protected
        // `.git` subpath — each rejected with the model-facing wording.
        denied(host.remove_file("relative.txt".into()), "relative.txt");
        denied(
            host.remove_file("/somewhere/else.txt".into()),
            "/somewhere/else.txt",
        );
        let hook = ws.join(".git/hooks/pre-commit");
        std::fs::write(&hook, "#!/bin/sh").unwrap();
        denied(
            host.remove_file(hook.to_str().unwrap().into()),
            hook.to_str().unwrap(),
        );
        assert!(hook.exists(), "a denied removal must not remove");

        // A workspace-internal symlink whose parent points outside must not
        // escape the workspace: the outside victim survives.
        let victim = outside.join("victim.txt");
        std::fs::write(&victim, "secret").unwrap();
        std::os::unix::fs::symlink(&outside, ws.join("escape")).unwrap();
        let via_symlink = ws.join("escape/victim.txt");
        assert!(host
            .remove_file(via_symlink.to_str().unwrap().into())
            .is_err());
        assert!(
            victim.exists(),
            "a symlinked parent must not escape the workspace"
        );

        // Unlinking a symlink removes the link, never what it points at.
        let pointee = ws.join("pointee.txt");
        std::fs::write(&pointee, "keep me").unwrap();
        let link = ws.join("link.txt");
        std::os::unix::fs::symlink("pointee.txt", &link).unwrap();
        host.remove_file(link.to_str().unwrap().into()).unwrap();
        assert!(link.symlink_metadata().is_err(), "the link must be gone");
        assert_eq!(std::fs::read_to_string(&pointee).unwrap(), "keep me");

        // An in-scope file is actually removed.
        let inside = ws.join("goner.txt");
        std::fs::write(&inside, "x").unwrap();
        host.remove_file(inside.to_str().unwrap().into()).unwrap();
        assert!(!inside.exists());

        // A move writes its destination, then removes its source. Through
        // a link to the source that removal would delete the new content.
        let path = |name: &str| ws.join(name).to_str().unwrap().to_owned();
        std::fs::write(path("source.txt"), "old").unwrap();
        std::os::unix::fs::symlink("source.txt", path("alias.txt")).unwrap();
        host.replace_file(path("alias.txt"), "new".into()).unwrap();
        let err = host.remove_file(path("source.txt")).unwrap_err();
        assert!(err.starts_with("cannot remove "), "{err}");
        assert_eq!(std::fs::read_to_string(path("source.txt")).unwrap(), "new");
        // The same on a volume that folds case, and only there.
        std::fs::write(path("Report"), "old").unwrap();
        let folds_case = ws.join("report").exists();
        host.replace_file(path("report"), "new".into()).unwrap();
        assert_eq!(host.remove_file(path("Report")).is_err(), folds_case);
        assert_eq!(std::fs::read_to_string(path("report")).unwrap(), "new");
        // A file written and removed under one name is the caller's intent.
        host.remove_file(path("report")).unwrap();
        std::fs::remove_dir_all(&base).unwrap();
    }

    /// A symlink that is itself the target of the call: removal unlinks the
    /// link and leaves what it points at, a write lands on what it points at
    /// and leaves the link. A link out of the workspace is no escape either way.
    #[cfg(unix)]
    #[test]
    fn remove_unlinks_a_leaf_symlink_and_replace_writes_through_it() {
        use std::os::unix::fs::symlink;
        let base = tempfile::tempdir().unwrap();
        let ws = base.path().join("ws");
        let outside = base.path().join("outside");
        std::fs::create_dir_all(&ws).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        let victim = outside.join("victim.txt");
        std::fs::write(&victim, "secret").unwrap();
        let mut host = HostState {
            module_id: "test".to_owned(),
            auth_declared: false,
            sidecar: None,
            held_locks: BTreeSet::new(),
            wasi_resources: WasiResources::with_preopens(&WasmLinkConfig::default(), &[]),
            limits: store_limits(16),
            policy: Some(Policy::workspace_write([ws.clone()])),
            parameters_json: String::new(),
            written: Vec::new(),
        };
        use sakanacode::tool::host::Host as _;
        let path = |name: &str| ws.join(name).to_str().unwrap().to_owned();

        symlink(&victim, ws.join("leak")).unwrap();
        let err = host.replace_file(path("leak"), "fresh".into()).unwrap_err();
        assert_eq!(
            err,
            format!(
                "denied: writing {} is not allowed by the policy",
                path("leak")
            )
        );
        host.remove_file(path("leak")).unwrap();
        assert!(ws.join("leak").symlink_metadata().is_err());
        assert_eq!(std::fs::read_to_string(&victim).unwrap(), "secret");

        std::fs::write(ws.join("a.txt"), "old").unwrap();
        symlink("a.txt", ws.join("live")).unwrap();
        host.replace_file(path("live"), "fresh".into()).unwrap();
        host.replace_binary_file(path("live"), b"fresher".to_vec())
            .unwrap();
        assert!(ws.join("live").symlink_metadata().unwrap().is_symlink());
        assert_eq!(
            std::fs::read_to_string(ws.join("a.txt")).unwrap(),
            "fresher"
        );
    }

    /// The `replace-file` import shares the same confinement: a symlinked
    /// parent pointing outside the workspace cannot be used to overwrite an
    /// outside file, and an in-scope write goes through and preserves mode.
    #[cfg(unix)]
    #[test]
    fn replace_file_import_cannot_escape_via_symlink() {
        let base = std::env::temp_dir().join(format!("sakanacode_replace_{}", std::process::id()));
        let ws = base.join("ws");
        let outside = base.join("outside");
        std::fs::create_dir_all(&ws).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        let mut host = HostState {
            module_id: "test".to_owned(),
            auth_declared: false,
            sidecar: None,
            held_locks: BTreeSet::new(),
            wasi_resources: WasiResources::with_preopens(&WasmLinkConfig::default(), &[]),
            limits: store_limits(16),
            policy: Some(Policy::workspace_write([ws.clone()])),
            parameters_json: String::new(),
            written: Vec::new(),
        };
        use sakanacode::tool::host::Host as _;

        let victim = outside.join("victim.txt");
        std::fs::write(&victim, "secret").unwrap();
        std::os::unix::fs::symlink(&outside, ws.join("escape")).unwrap();
        let via_symlink = ws.join("escape/victim.txt");
        assert!(host
            .replace_file(via_symlink.to_str().unwrap().into(), "clobbered".into())
            .is_err());
        assert_eq!(std::fs::read_to_string(&victim).unwrap(), "secret");

        let inside = ws.join("nested/note.txt");
        host.replace_file(inside.to_str().unwrap().into(), "hello".into())
            .unwrap();
        assert_eq!(std::fs::read_to_string(&inside).unwrap(), "hello");
        std::fs::remove_dir_all(&base).unwrap();
    }

    /// The session policy maps onto mounts: exactly the workspace roots,
    /// writable only when the policy writes, the filesystem root under full
    /// access — and never the cwd, which resolves paths as a string and must
    /// not smuggle write access the policy did not grant.
    #[test]
    fn policy_maps_onto_mounts_without_widening() {
        let ws = std::env::temp_dir().join(format!("sakanacode_mounts_{}", std::process::id()));
        std::fs::create_dir_all(&ws).unwrap();
        let elsewhere = Path::new("/somewhere/else");

        let mounts = policy_preopens(&Policy::workspace_write([ws.clone()]), elsewhere);
        assert_eq!(
            mounts,
            vec![Preopen {
                path: ws.clone(),
                writable: true
            }]
        );

        let mounts = policy_preopens(&Policy::read_only([ws.clone()]), elsewhere);
        assert_eq!(
            mounts,
            vec![Preopen {
                path: ws.clone(),
                writable: false
            }]
        );

        let mounts = policy_preopens(&Policy::full_access(), elsewhere);
        assert_eq!(
            mounts,
            vec![Preopen {
                path: PathBuf::from("/"),
                writable: true
            }]
        );
        drop(std::fs::remove_dir_all(&ws));
    }
    #[test]
    fn network_links_declare_the_network_capability() {
        let net = WasmLinkConfig {
            wasi: true,
            wasi_http: true,
            wasi_network: false,
        };
        assert_eq!(link_capabilities(&net), vec![ToolCapability::Network]);
        let sockets = WasmLinkConfig {
            wasi: true,
            wasi_http: false,
            wasi_network: true,
        };
        assert_eq!(link_capabilities(&sockets), vec![ToolCapability::Network]);
        // No networking linked -> nothing declared (and never host control).
        let offline = WasmLinkConfig {
            wasi: true,
            wasi_http: false,
            wasi_network: false,
        };
        assert!(link_capabilities(&offline).is_empty());
    }

    const VALID: &str = r#"
name = "@example/weather"
version = "0.1.0"
description = "Fetches current weather for a location."
kind = "tool.wasm_module"
api_version = "1.0.0"
source = "./weather.wasm"
trust = "sandboxed-runtime"

[[tools]]
type = "function"
name = "get_weather"
description = "Get current weather for a location."

[tools.parameters]
type = "object"
required = ["location"]

[tools.parameters.properties.location]
type = "string"
description = "City or place name."

[[tools]]
type = "function"
name = "get_weather_condition"
description = "Get the current weather condition glyph for a location."

[tools.parameters]
type = "object"
required = ["location"]

[tools.parameters.properties.location]
type = "string"
description = "City or place name."

[links]
wasi = true
wasi_http = true

[limits]
timeout_ms = 5000
memory_mb = 32
max_output_bytes = 4096
"#;

    fn weather_module() -> Arc<WasmTool> {
        let manifest_path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../test_modules/weather_tool/manifest.toml");
        let manifest = WasmToolManifest::load_toml(&manifest_path).unwrap();
        Arc::new(WasmTool::load(manifest).unwrap())
    }

    #[test]
    fn valid_manifest_loads() {
        let manifest = WasmToolManifest::from_toml_str(VALID).unwrap();
        assert_eq!(manifest.name(), "@example/weather");
        let names: Vec<&str> = manifest.tools.iter().map(ToolSpec::name).collect();
        assert_eq!(names, vec!["get_weather", "get_weather_condition"]);
        // Defaults: on unless it opts out, no capabilities beyond its links.
        assert!(manifest.default_enabled);
        assert!(manifest.capabilities.is_empty());
    }

    #[test]
    fn tool_entry_point_uses_a_sync_linker() {
        let manifest = WasmToolManifest::from_toml_str(VALID).unwrap();
        let _: Linker<HostState> = build_default_linker!(ToolModule, manifest.links()).unwrap();
    }

    #[test]
    fn manifest_declared_capabilities_union_with_links() {
        // Links HTTP (network) and declares the reach a link can't express.
        // Root keys go above the first [[tools]] table so TOML binds them to
        // the manifest.
        let toml = VALID.replacen(
            "[[tools]]",
            "capabilities = [\"screen_capture\", \"host_input\"]\ndefault_enabled = false\n\n[[tools]]",
            1,
        );
        let manifest = WasmToolManifest::from_toml_str(&toml).unwrap();
        assert!(!manifest.default_enabled);

        let caps = manifest.declared_capabilities();
        // Network from the link, plus the two declared, with no duplicates.
        assert!(caps.contains(&ToolCapability::Network));
        assert!(caps.contains(&ToolCapability::ScreenCapture));
        assert!(caps.contains(&ToolCapability::HostInput));
        assert_eq!(caps.len(), 3);
    }

    #[test]
    fn build_metadata_is_runtime_inert() {
        let with_build = format!("{VALID}\n[build]\ntoolchain = \"tinygo\"\n");
        WasmToolManifest::from_toml_str(&with_build).unwrap();
    }

    #[test]
    fn manifest_without_tools_fails() {
        let bad = VALID
            .replace("[[tools]]", "[[was_tools]]")
            .replace("[tools.", "[was_tools.");
        let err = WasmToolManifest::from_toml_str(&bad).unwrap_err();
        assert!(matches!(
            err,
            crate::wasm_runtime::ManifestLoadError::Validation(
                crate::wasm_runtime::ManifestError::InvalidToolDef { .. }
            )
        ));
    }

    #[test]
    fn manifest_with_duplicate_tool_names_fails() {
        let bad = VALID.replace("get_weather_condition", "get_weather");
        let err = WasmToolManifest::from_toml_str(&bad).unwrap_err();
        assert!(err.to_string().contains("duplicate tool name"));
    }

    #[test]
    fn wasi_network_requires_wasi() {
        let bad = VALID.replace("wasi = true", "wasi = false");
        let err = WasmToolManifest::from_toml_str(&bad).unwrap_err();
        assert!(err.to_string().contains("wasi_http requires links.wasi"));
    }

    #[test]
    fn wasi_socket_network_requires_wasi() {
        let bad = VALID
            .replace("wasi_http = true", "wasi_http = false\nwasi_network = true")
            .replace("wasi = true", "wasi = false");
        let err = WasmToolManifest::from_toml_str(&bad).unwrap_err();
        assert!(err.to_string().contains("wasi_network requires links.wasi"));
    }

    const AUTH_BLOCK: &str = r#"
[[auth]]
provider = "google-workspace"
kind = "oauth2"
scopes = ["https://www.googleapis.com/auth/drive"]
"#;

    #[test]
    fn auth_declarations_parse() {
        let manifest = WasmToolManifest::from_toml_str(&format!("{VALID}{AUTH_BLOCK}")).unwrap();
        assert_eq!(manifest.auth.len(), 1);
        assert_eq!(manifest.auth[0].provider, "google-workspace");
        assert_eq!(manifest.auth[0].kind, AUTH_KIND_OAUTH2);
        assert_eq!(manifest.auth[0].scopes.len(), 1);
        // Without [[auth]], none are declared.
        assert!(WasmToolManifest::from_toml_str(VALID)
            .unwrap()
            .auth
            .is_empty());
    }

    const SERVICES: &str = r#"
[[services]]
id = "drive"
name = "Google Drive"
scopes = ["scope/drive"]
tools = ["get_weather"]

[[services]]
id = "docs"
name = "Google Docs"
scopes = ["scope/docs"]
tools = ["get_weather_condition"]
default_enabled = false
"#;

    #[test]
    fn services_gate_tools_and_scopes() {
        let manifest = WasmToolManifest::from_toml_str(&format!("{VALID}{SERVICES}")).unwrap();
        assert_eq!(manifest.default_enabled_services(), set(&["drive"]));

        let names: Vec<&str> = manifest
            .active_tools(&set(&["drive"]))
            .iter()
            .map(ToolSpec::name)
            .map(|n| {
                if n == "get_weather" {
                    "get_weather"
                } else {
                    "other"
                }
            })
            .collect();
        assert_eq!(names, vec!["get_weather"]);
        assert_eq!(
            manifest.active_scopes(&set(&["drive"])),
            vec!["scope/drive"]
        );

        assert_eq!(manifest.active_tools(&set(&["drive", "docs"])).len(), 2);
        assert_eq!(
            manifest.active_scopes(&set(&["drive", "docs"])),
            vec!["scope/docs", "scope/drive"]
        );

        assert!(manifest.active_tools(&BTreeSet::new()).is_empty());
        assert!(manifest.active_scopes(&BTreeSet::new()).is_empty());
    }

    /// Append widens; removal switches to replace (see [`connect_request`]).
    #[test]
    fn connect_appends_additions_and_replaces_on_removal() {
        let manifest = WasmToolManifest::from_toml_str(&format!("{VALID}{SERVICES}")).unwrap();
        let both = set(&["drive", "docs"]);

        assert_eq!(
            connect_request(&manifest, &both, &BTreeSet::new()),
            (
                "append",
                vec!["scope/docs".to_owned(), "scope/drive".to_owned()]
            )
        );
        assert_eq!(
            connect_request(&manifest, &both, &set(&["drive"])),
            ("append", vec!["scope/docs".to_owned()])
        );
        assert_eq!(
            connect_request(&manifest, &set(&["drive"]), &set(&["drive", "docs"])),
            ("replace", vec!["scope/drive".to_owned()])
        );
        assert_eq!(
            connect_request(&manifest, &both, &both),
            (
                "append",
                vec!["scope/docs".to_owned(), "scope/drive".to_owned()]
            )
        );
    }

    /// Structured JSON parses into facts; prose falls back to detail alone.
    #[test]
    fn auth_reports_parse_structured_and_fall_back_to_prose() {
        let structured = AuthReport::parse(
            r#"{"connected": true, "granted_scopes": ["scope/drive"], "detail": "Connected."}"#,
        );
        assert_eq!(structured.connected, Some(true));
        assert_eq!(
            structured.granted_scopes.as_deref(),
            Some(&["scope/drive".to_owned()][..])
        );
        assert_eq!(structured.detail(), "Connected.");

        let prose = AuthReport::parse("Signed in as alice@example.com.");
        assert_eq!(prose.connected, None);
        assert_eq!(prose.granted_scopes, None);
        assert_eq!(prose.detail(), "Signed in as alice@example.com.");
    }

    /// Partial consent covers only services whose scopes all arrived.
    #[test]
    fn reported_scopes_map_onto_services_via_the_manifest() {
        let manifest = WasmToolManifest::from_toml_str(&format!("{VALID}{SERVICES}")).unwrap();
        let enabled = set(&["drive", "docs"]);

        let partial = vec!["scope/drive".to_owned()];
        assert_eq!(
            services_covered(&manifest, &partial, &enabled),
            set(&["drive"])
        );
        let full = vec![
            "scope/drive".to_owned(),
            "scope/docs".to_owned(),
            "scope/unrelated".to_owned(),
        ];
        assert_eq!(
            services_covered(&manifest, &full, &enabled),
            set(&["drive", "docs"])
        );
        assert_eq!(services_covered(&manifest, &[], &enabled), BTreeSet::new());
    }

    /// Grants persist per module and clear on an empty set.
    #[test]
    fn grants_round_trip_and_authless_modules_are_always_granted() {
        let manifest = WasmToolManifest::from_toml_str(&format!("{VALID}{SERVICES}")).unwrap();
        assert_eq!(granted_services(&manifest), enabled_services(&manifest));

        let path = std::env::temp_dir()
            .join(format!("sakanacode-grants-test-{}", std::process::id()))
            .join("config.toml");
        let _ = std::fs::remove_file(&path);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();

        let mut grants = ToolServiceGrants::load(&path).unwrap();
        assert!(grants.modules.is_empty());
        grants
            .modules
            .insert("@example/weather".into(), vec!["drive".into()]);
        grants.save(&path).unwrap();

        let reread = ToolServiceGrants::load(&path).unwrap();
        assert_eq!(
            reread.modules.get("@example/weather"),
            Some(&vec!["drive".to_owned()])
        );

        let mut cleared = reread;
        cleared.modules.remove("@example/weather");
        cleared.save(&path).unwrap();
        assert!(ToolServiceGrants::load(&path).unwrap().modules.is_empty());
    }

    #[test]
    fn tools_claimed_by_no_service_are_always_on() {
        let one = r#"
[[services]]
id = "drive"
name = "Google Drive"
tools = ["get_weather"]
"#;
        let manifest = WasmToolManifest::from_toml_str(&format!("{VALID}{one}")).unwrap();
        let off = manifest.active_tools(&BTreeSet::new());
        assert_eq!(off.len(), 1);
        assert_eq!(off[0].name(), "get_weather_condition");
    }

    #[test]
    fn host_tools_are_declared_hidden_from_the_model_and_host_table_passes_through() {
        // Top-level keys precede the fixture's tables.
        let with = |names: &str| {
            let mut toml = VALID.replace(
                "trust = \"sandboxed-runtime\"",
                &format!("trust = \"sandboxed-runtime\"\nhost_tools = [{names}]"),
            );
            toml.push_str("\n[host.attachments]\npick = \"connect\"\n");
            toml
        };
        let manifest = WasmToolManifest::from_toml_str(&with("\"get_weather\"")).unwrap();
        let active = manifest.active_tools(&BTreeSet::new());
        let names: Vec<&str> = active.iter().map(ToolSpec::name).collect();
        assert_eq!(names, vec!["get_weather_condition"]);
        assert_eq!(manifest.host["attachments"]["pick"], "connect");

        let err = WasmToolManifest::from_toml_str(&with("\"nope\"")).unwrap_err();
        assert!(err.to_string().contains("host_tools"), "{err}");
    }

    #[test]
    fn service_manifests_are_validated() {
        let dup = format!("{VALID}{SERVICES}{SERVICES}");
        assert!(WasmToolManifest::from_toml_str(&dup)
            .unwrap_err()
            .to_string()
            .contains("duplicate service id"));

        let unknown = format!("{VALID}{}", SERVICES.replace("\"get_weather\"", "\"nope\""));
        assert!(WasmToolManifest::from_toml_str(&unknown)
            .unwrap_err()
            .to_string()
            .contains("unknown tool"));
    }

    #[test]
    fn display_name_falls_back_to_the_id() {
        let manifest = WasmToolManifest::from_toml_str(VALID).unwrap();
        assert_eq!(manifest.display_name(), "@example/weather");
        let named = VALID.replace(
            "name = \"@example/weather\"",
            "name = \"@example/weather\"\ndisplay_name = \"Weather\"",
        );
        assert_eq!(
            WasmToolManifest::from_toml_str(&named)
                .unwrap()
                .display_name(),
            "Weather"
        );
    }

    fn set(ids: &[&str]) -> BTreeSet<String> {
        ids.iter().map(|s| (*s).to_owned()).collect()
    }

    #[test]
    fn auth_with_unknown_kind_fails() {
        let bad = format!("{VALID}{}", AUTH_BLOCK.replace("oauth2", "saml"));
        let err = WasmToolManifest::from_toml_str(&bad).unwrap_err();
        assert!(err.to_string().contains("[[auth]] kind"), "{err:#}");
    }

    #[test]
    fn auth_with_empty_provider_fails() {
        let bad = format!("{VALID}{}", AUTH_BLOCK.replace("google-workspace", ""));
        let err = WasmToolManifest::from_toml_str(&bad).unwrap_err();
        assert!(err.to_string().contains("non-empty provider"), "{err:#}");
    }

    #[test]
    fn auth_with_duplicate_provider_fails() {
        let bad = format!("{VALID}{AUTH_BLOCK}{AUTH_BLOCK}");
        let err = WasmToolManifest::from_toml_str(&bad).unwrap_err();
        assert!(
            err.to_string().contains("duplicate auth provider"),
            "{err:#}"
        );
    }

    #[test]
    fn weather_component_registers_each_listed_tool() {
        let module = weather_module();
        let registrations = module.registrations();
        let names: Vec<&str> = registrations.iter().map(|(spec, _)| spec.name()).collect();
        assert_eq!(names, vec!["get_weather", "get_weather_condition"]);
    }

    #[test]
    fn weather_component_invokes_without_network() {
        let module = weather_module();
        let output = module.invoke("get_weather", "{}").unwrap();
        assert_eq!(output.exit_code, Some(1));
        assert!(output.output.contains("missing required argument"));
    }

    #[test]
    fn weather_component_reports_unknown_tool_as_result() {
        let module = weather_module();
        let output = module.invoke("nope", "{}").unwrap();
        assert_eq!(output.exit_code, Some(1));
        assert!(output.output.contains("unknown tool: nope"));
    }

    #[tokio::test]
    async fn weather_component_invokes_mock_http_server_through_tool_impl() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/Tokyo"))
            .and(query_param("format", "j1"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "current_condition": [{
                    "temp_C": "21",
                    "FeelsLikeC": "20",
                    "humidity": "55",
                    "windspeedKmph": "12",
                    "weatherDesc": [{ "value": "Sunny" }]
                }]
            })))
            .expect(1)
            .mount(&server)
            .await;

        let module = weather_module();
        let registrations = module.registrations();
        let (spec, tool_impl) = registrations
            .iter()
            .find(|(spec, _)| spec.name() == "get_weather")
            .unwrap();

        let spec_json = serde_json::to_value(spec).unwrap();
        assert_eq!(
            spec_json["parameters"]["properties"]["api_endpoint"]["type"],
            "string"
        );

        let args = serde_json::json!({
            "location": "Tokyo",
            "api_endpoint": server.uri(),
        })
        .to_string();
        let cwd = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        let cancel = CancellationToken::new();
        let policy = Policy::full_access();
        let tool_args = ToolArgs::new(
            &args,
            &cwd,
            &policy,
            &cancel,
            AgentState::test_default(LlmClient::new_null()),
            "test-session",
        )
        .unwrap();

        let output = tool_impl.invoke(tool_args).await.unwrap();
        assert_eq!(output.exit_code, None, "{}", output.output);
        assert_eq!(
            output.output,
            "Weather for Tokyo: Sunny, 21C (feels like 20C), humidity 55%, wind 12 km/h."
        );
    }

    #[tokio::test]
    async fn weather_condition_tool_invokes_mock_http_server_through_tool_impl() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/Tokyo"))
            .and(query_param("format", "%c"))
            .respond_with(ResponseTemplate::new(200).set_body_string("☀️  \n"))
            .expect(1)
            .mount(&server)
            .await;

        let module = weather_module();
        let registrations = module.registrations();
        let (_spec, tool_impl) = registrations
            .iter()
            .find(|(spec, _)| spec.name() == "get_weather_condition")
            .unwrap();

        let args = serde_json::json!({
            "location": "Tokyo",
            "api_endpoint": server.uri(),
        })
        .to_string();
        let cwd = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        let cancel = CancellationToken::new();
        let policy = Policy::full_access();
        let tool_args = ToolArgs::new(
            &args,
            &cwd,
            &policy,
            &cancel,
            AgentState::test_default(LlmClient::new_null()),
            "test-session",
        )
        .unwrap();

        let output = tool_impl.invoke(tool_args).await.unwrap();
        assert_eq!(output.exit_code, None, "{}", output.output);
        assert_eq!(output.output, "Weather condition for Tokyo: ☀️");
    }

    /// The `@test/increment` fixture, loaded from disk (not embedded), so these
    /// tests exercise the same disk-install path a third-party tool uses.
    fn increment_module() -> Arc<WasmTool> {
        let manifest_path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../test_modules/increment/manifest.toml");
        let manifest = WasmToolManifest::load_toml(&manifest_path).unwrap();
        Arc::new(WasmTool::load(manifest).unwrap())
    }

    /// Invoke the `increment` tool on `file`, mounting `dir` writable — the
    /// full path a real call takes, `invoke_wasm_tool` and its preopens
    /// included, so the module actually touches the filesystem.
    async fn call_increment(
        tool: &Arc<WasmTool>,
        dir: &Path,
        file: &Path,
        cancel: &CancellationToken,
    ) -> anyhow::Result<ToolOutput> {
        let (_spec, tool_impl) = tool
            .registrations()
            .into_iter()
            .find(|(spec, _)| spec.name() == "increment")
            .expect("increment tool registered");
        let args = serde_json::json!({ "path": file }).to_string();
        let policy = Policy::workspace_write([dir.to_path_buf()]);
        let tool_args = ToolArgs::new(
            &args,
            dir,
            &policy,
            cancel,
            AgentState::test_default(LlmClient::new_null()),
            "test-session",
        )
        .unwrap();
        tool_impl.invoke(tool_args).await
    }

    /// A disk-installed module reads and writes a workspace file through the
    /// host's preopen mounts: absent creates `0`, and each later call reads,
    /// increments, and persists.
    #[tokio::test]
    async fn increment_tool_creates_then_increments_through_preopen_mounts() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("counter.txt");
        let module = increment_module();
        let cancel = CancellationToken::new();
        let call = || async {
            call_increment(&module, dir.path(), &file, &cancel)
                .await
                .unwrap()
        };

        let first = call().await;
        assert_eq!(first.exit_code, None, "{}", first.output);
        assert_eq!(first.output, "0");
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "0");

        assert_eq!(call().await.output, "1");
        assert_eq!(call().await.output, "2");
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "2");
    }

    /// A call cancelled before a worker picks it up never runs the module:
    /// the caller may already be gone, so nothing may land on disk later.
    #[tokio::test]
    async fn a_call_cancelled_before_it_starts_never_runs() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("counter.txt");
        let cancel = CancellationToken::new();
        cancel.cancel();

        let error = call_increment(&increment_module(), dir.path(), &file, &cancel)
            .await
            .unwrap_err();
        assert_eq!(error.to_string(), "cancelled");
        assert!(!file.exists());
    }
}
