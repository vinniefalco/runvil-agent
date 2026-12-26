//! Permissions and discovery restrictions that survive a replay.

use runvil_types::Error;
use serde_json::{Value, json};

use super::{ExecEnv, PluginOptions};

pub(super) fn conflict(detail: &str) -> Error {
    Error::setup(
        "replay_policy",
        format!("incompatible replay setup: {detail}"),
    )
    .with_prose("Check the recording and the workspace permissions for this run.")
}

// If I resume this run tomorrow on another computer, with different credentials,
// faster hardware, a different service subscription and different debugging
// preferences, why would I need this value? Name what would break without it.
pub(super) fn snapshot(env: &ExecEnv) -> Value {
    let req = &env.request;
    let workdir = req.workdir.is_some()
        || env
            .jstate
            .pinned
            .as_ref()
            .is_some_and(|parent| parent.agent["policy"]["vfs"] == "workdir");
    manifest(
        &req.plugins,
        &super::workspace::grants(&req.origin),
        workdir,
    )
}

fn manifest(plugins: &PluginOptions, workspace: &Value, workdir: bool) -> Value {
    json!({
        "version": 1,
        "agent_version": env!("CARGO_PKG_VERSION"),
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
            manifest(&plugins, &grants, true),
            json!({
                "version": 1,
                "agent_version": env!("CARGO_PKG_VERSION"),
                "policy": {"workspace": grants, "vfs": "workdir"},
                "plugins": {"policy": {"no_user": true, "no_system": false, "no_default": true}},
            })
        );
    }
}
