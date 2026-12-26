//! Agent-owned launch facts. Archived endpoint identities are comparisons,
//! never connection strings, credentials or Plugin search paths.

use std::fmt::Write as _;

use harness_client::{DEFAULT_BRAVE_BASE_URL, Dialect};
use runvil::harness::RunModels;
use runvil_client::{BaseUrl, Endpoint};
use runvil_types::{Error, ModelId};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};
use url::Url;

use super::broker::{self, ModelOptions};
use super::{ExecEnv, PluginOptions};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct EndpointId {
    origin: String,
    route_id: String,
}

impl EndpointId {
    pub(super) fn new(url: &str) -> Result<Self, Error> {
        let parsed = Url::parse(url).map_err(|_| conflict("invalid endpoint URL"))?;
        let mut route_id = String::with_capacity(64);
        for byte in Sha256::digest(parsed.as_str().as_bytes()) {
            let _ = write!(route_id, "{byte:02x}");
        }
        Ok(Self {
            origin: parsed.origin().ascii_serialization(),
            // Path segments can be private. Still distinguish deployments
            // sharing the same origin, even on keyless local servers.
            route_id,
        })
    }

    pub(super) fn brave(options: &ModelOptions) -> Result<Self, Error> {
        let base = options
            .stored_brave_url
            .as_deref()
            .unwrap_or(DEFAULT_BRAVE_BASE_URL);
        let url = BaseUrl::new(base)?;
        Self::new(url.url())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct Target {
    server: String,
    model: String,
    provider: String,
    dialect: Dialect,
    endpoint: EndpointId,
    deployment: Option<String>,
}

impl Target {
    pub(super) fn new(slug: &str, id: &ModelId, endpoint: &Endpoint) -> Result<Self, Error> {
        let (_, raw) = broker::direct_parts(slug).ok_or_else(|| conflict("invalid slug"))?;
        let deployment = (raw != id.name())
            .then(|| raw.split_once('/').map(|(name, _)| name.trim().to_owned()))
            .flatten();
        Ok(Self {
            server: id.server().to_owned(),
            model: id.name().to_owned(),
            provider: endpoint.provider().name.clone(),
            dialect: endpoint.dialect(),
            endpoint: EndpointId::new(endpoint.base_url().url())?,
            deployment,
        })
    }

    pub(super) fn matches(&self, id: &ModelId) -> bool {
        self.server == id.server() && self.model == id.name()
    }

    fn upstream(&self) -> String {
        self.deployment.as_ref().map_or_else(
            || self.model.clone(),
            |name| format!("{name}/{}", self.model),
        )
    }

    pub(super) fn slug(&self) -> Result<String, Error> {
        if let Some(name) = &self.deployment
            && (self.provider != "runpod"
                || name.is_empty()
                || !name
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_')))
        {
            return Err(conflict("invalid deployment"));
        }
        Ok(format!("{}/{}", self.server, self.upstream()))
    }
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub(super) enum Routes {
    Offline,
    Direct {
        targets: Vec<Target>,
        brave: Option<EndpointId>,
    },
}

pub(super) fn conflict(detail: &str) -> Error {
    Error::setup(
        "replay_route",
        format!("incompatible replay route: {detail}"),
    )
    .with_prose("Use the recorded endpoint and roles or fork at record zero to select new models.")
}

impl Routes {
    /// Trace only the origin. API path segments can contain credentials,
    /// and an archived identity is never trusted as a connection string.
    pub(super) fn trace_origin(&self) -> Option<String> {
        let endpoint = match self {
            Self::Direct { targets, .. } => &targets.first()?.endpoint,
            Self::Offline => return None,
        };
        let url = Url::parse(&endpoint.origin).ok()?;
        matches!(url.scheme(), "https" | "http").then(|| url.origin().ascii_serialization())
    }

    pub(super) fn restore(
        agent: &Value,
        (roles, catalog): &RunModels,
        options: &ModelOptions,
    ) -> Result<(Self, Option<ModelId>), Error> {
        if agent["version"] != 1 {
            return Err(conflict("missing or unsupported Agent metadata"));
        }
        let routes: Self = serde_json::from_value(agent["routes"].clone())
            .map_err(|_| conflict("invalid saved routes"))?;
        match &routes {
            Self::Direct { targets, .. } => {
                if targets.is_empty()
                    || targets.len() != catalog.models().len()
                    || catalog.models().iter().any(|info| {
                        targets
                            .iter()
                            .filter(|target| target.matches(info.id()))
                            .count()
                            != 1
                    })
                {
                    return Err(conflict("missing or ambiguous direct deployment"));
                }
            }
            Self::Offline if !catalog.models().is_empty() => {
                return Err(conflict("invalid offline catalog"));
            }
            Self::Offline => {}
        }
        for (role, raw) in broker::parse_role_entries(&options.role_models)? {
            if !roles
                .get(&role)
                .is_some_and(|info| routes.accepts(info.id(), &raw))
            {
                return Err(conflict(&format!("{} role changed", role.as_str())));
            }
        }
        // An explicit default role may have shadowed a different selection.
        // Pass the exact requested identity to Session, which compares both
        // the original selection and the effective default before startup.
        let selected = options
            .model
            .as_ref()
            .map(|raw| {
                catalog
                    .models()
                    .iter()
                    .find(|info| routes.accepts(info.id(), raw))
                    .map(|info| info.id().clone())
                    .ok_or_else(|| conflict("model selection changed"))
            })
            .transpose()?;
        Ok((routes, selected))
    }

    fn accepts(&self, id: &ModelId, raw: &str) -> bool {
        match self {
            Self::Direct { targets, .. } => {
                broker::direct_parts(raw).is_some_and(|(server, model)| {
                    server.eq_ignore_ascii_case(id.server())
                        && targets
                            .iter()
                            .any(|target| target.matches(id) && target.upstream() == model)
                })
            }
            Self::Offline => false,
        }
    }
}

// If I resume this run tomorrow on another computer, with different credentials,
// faster hardware, a different service subscription and different debugging
// preferences, why would I need this value? Name what would break without it.
pub(super) fn snapshot(env: &ExecEnv, routes: &Routes) -> Value {
    let req = &env.request;
    let workdir = req.workdir.is_some()
        || env
            .jstate
            .pinned
            .as_ref()
            .is_some_and(|parent| parent.agent["policy"]["vfs"] == "workdir");
    manifest(
        routes,
        &req.plugins,
        &super::workspace::grants(&req.origin),
        workdir,
    )
}

fn manifest(routes: &Routes, plugins: &PluginOptions, workspace: &Value, workdir: bool) -> Value {
    json!({
        "version": 1,
        "agent_version": env!("CARGO_PKG_VERSION"),
        "routes": routes,
        "policy": {
            "workspace": workspace,
            "vfs": if workdir { "workdir" } else { "memory" },
        },
        "plugins": {
            "policy": {
                "no_user": plugins.no_user,
                "no_system": plugins.no_system,
                "no_default": plugins.no_default || !plugins.files.is_empty(),
            },
        },
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn manifest_keeps_effective_restrictions_not_local_paths() {
        let mut plugins = PluginOptions::default();
        plugins.files.push("local-library".into());
        plugins.dirs.push("local-directory".into());
        plugins.no_user = true;
        let grants = json!({"plugins": [], "mcp": null});
        assert_eq!(
            manifest(&Routes::Offline, &plugins, &grants, true),
            json!({
                "version": 1,
                "agent_version": env!("CARGO_PKG_VERSION"),
                "routes": {"kind": "offline"},
                "policy": {"workspace": grants, "vfs": "workdir"},
                "plugins": {"policy": {"no_user": true, "no_system": false, "no_default": true}},
            })
        );
    }
}
