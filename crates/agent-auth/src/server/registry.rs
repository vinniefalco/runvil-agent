//! Read-only adapter exposing the official MCP Registry as reviewable editor drafts.

use runvil_mcp_registry::{
    InputField, RegistryClient, RegistryEntry, RegistryError, TransportChoice,
};
use serde::Serialize;
use url::Url;

use super::{HttpResponse, ServerState, json_error, json_ok};

#[derive(Serialize)]
struct RegistrySearchPayload {
    entries: Vec<RegistryEntryView>,
    next_cursor: Option<String>,
    skipped: usize,
}

#[derive(Serialize)]
struct RegistryEntryView {
    name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    title: Option<String>,
    description: String,
    version: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    website_url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    repository_url: Option<String>,
    choices: Vec<RegistryChoiceView>,
}

#[derive(Serialize)]
struct RegistryChoiceView {
    kind: &'static str,
    label: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    detail: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    unsupported_reason: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    draft: Option<McpDraftView>,
}

#[derive(Serialize)]
struct McpDraftView {
    suggested_name: String,
    transport: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    command: Option<String>,
    args: Vec<String>,
    inputs: Vec<DraftInputView>,
    requires_manual_review: bool,
}

#[derive(Serialize)]
struct DraftInputView {
    key: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    description: Option<String>,
    is_required: bool,
    is_secret: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    default_value: Option<String>,
}

pub(super) async fn handle_registry_search(target_url: &Url, state: &ServerState) -> HttpResponse {
    let mut query = String::new();
    let mut cursor: Option<String> = None;
    for (k, v) in target_url.query_pairs() {
        match k.as_ref() {
            "search" => query = v.into_owned(),
            "cursor" if !v.trim().is_empty() => cursor = Some(v.into_owned()),
            _ => {}
        }
    }
    let client = match &state.registry_origin {
        Some(origin) => RegistryClient::with_origin(origin.clone()),
        None => RegistryClient::new(),
    };
    let client = match client {
        Ok(client) => client,
        Err(err) => return json_error(500, "Internal Server Error", &err.to_string()),
    };
    match client.search(&query, cursor.as_deref()).await {
        Ok(page) => json_ok(&RegistrySearchPayload {
            entries: page.entries.into_iter().map(to_entry_view).collect(),
            next_cursor: page.next_cursor,
            skipped: page.skipped,
        }),
        Err(err) if err.is_rate_limited() => json_error(429, "Too Many Requests", &err.to_string()),
        Err(err @ RegistryError::InvalidQuery { .. }) => {
            json_error(400, "Bad Request", &err.to_string())
        }
        Err(err) => json_error(502, "Bad Gateway", &err.to_string()),
    }
}

fn to_entry_view(entry: RegistryEntry) -> RegistryEntryView {
    let suggested = suggest_local_name(&entry.name);
    let choices = entry
        .choices
        .into_iter()
        .map(|choice| to_choice_view(&suggested, choice))
        .collect();
    RegistryEntryView {
        name: entry.name,
        title: entry.title,
        description: entry.description,
        version: entry.version,
        website_url: entry.website_url,
        repository_url: entry.repository_url,
        choices,
    }
}

fn to_choice_view(suggested: &str, choice: TransportChoice) -> RegistryChoiceView {
    match choice {
        TransportChoice::Remote {
            url,
            headers,
            unsupported_reason,
        } => {
            let blocked = contains_template_or_shell(&url);
            let reason = unsupported_reason.or_else(|| {
                blocked.then(|| {
                    String::from(
                        "URL contains variable expansion or shell-like characters; enter manually",
                    )
                })
            });
            let draft = if reason.is_none() {
                Some(McpDraftView {
                    suggested_name: suggested.to_owned(),
                    transport: "remote",
                    url: Some(url.clone()),
                    command: None,
                    args: Vec::new(),
                    inputs: headers.into_iter().map(to_input_view).collect(),
                    requires_manual_review: false,
                })
            } else {
                None
            };
            RegistryChoiceView {
                kind: "remote",
                label: String::from("Streamable HTTP"),
                detail: Some(url),
                unsupported_reason: reason,
                draft,
            }
        }
        TransportChoice::Package {
            registry_type,
            identifier,
            version,
            command,
            args,
            env,
            unsupported_reason,
            ..
        } => {
            let detail = if version.is_empty() {
                format!("{registry_type}: {identifier}")
            } else {
                format!("{registry_type}: {identifier}@{version}")
            };
            let unsafe_arg = command.as_deref().is_some_and(contains_template_or_shell)
                || args.iter().any(|arg| contains_template_or_shell(arg));
            let reason = if unsafe_arg {
                Some(String::from(
                    "package contains variable expansion or shell syntax; configure manually",
                ))
            } else {
                unsupported_reason
            };
            let draft = if !unsafe_arg && let Some(cmd) = command {
                Some(McpDraftView {
                    suggested_name: suggested.to_owned(),
                    transport: "local",
                    url: None,
                    command: Some(cmd),
                    args,
                    inputs: env.into_iter().map(to_input_view).collect(),
                    requires_manual_review: true,
                })
            } else {
                None
            };
            RegistryChoiceView {
                kind: "package",
                label: format!("Package ({registry_type})"),
                detail: Some(detail),
                unsupported_reason: reason,
                draft,
            }
        }
        TransportChoice::Unsupported { label, reason } => RegistryChoiceView {
            kind: "unsupported",
            label,
            detail: None,
            unsupported_reason: Some(reason),
            draft: None,
        },
    }
}

fn to_input_view(field: InputField) -> DraftInputView {
    // Never prefill secrets from catalog metadata.
    let default_value = if field.is_secret {
        None
    } else {
        field.default_value
    };
    DraftInputView {
        key: field.name,
        description: field.description,
        is_required: field.is_required,
        is_secret: field.is_secret,
        default_value,
    }
}

fn suggest_local_name(full_name: &str) -> String {
    let tail = full_name.rsplit('/').next().unwrap_or(full_name);
    let mut out: String = tail
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '-' | '_') {
                c.to_ascii_lowercase()
            } else {
                '-'
            }
        })
        .collect();
    out = out.trim_matches('-').to_owned();
    if out.is_empty() {
        String::from("mcp-server")
    } else {
        out.chars().take(48).collect()
    }
}

fn contains_template_or_shell(text: &str) -> bool {
    text.contains("${")
        || text.contains("$(")
        || text.contains('`')
        || text.contains("&&")
        || text.contains("||")
        || text.contains(';')
        || text.contains('\n')
        || text.contains('\r')
}
