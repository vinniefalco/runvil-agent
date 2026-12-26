//! Execution of `runvil auth` subcommands and interactive credential recovery.

use std::fmt::Write as _;
use std::io::{self, BufRead as _, IsTerminal as _, Write as _};
use std::process::ExitCode;

use agent_auth::{
    ConsoleOptions, CredentialSource, CredentialStatus, CredentialStore, Dialect, Provider,
    VALID_ROLES, VerifyOutcome, catalog, discover_models, find_provider, login_openrouter_pkce,
    parse_role, read_secret_line, run_console, verify_credential,
};
use agent_host::{HostFailure, Redactor};
use runvil_types::{Error, ErrorCode, ErrorFact};
use serde::Serialize;
use serde_json::Value;

use crate::cli::{
    AuthAddEndpointArgs, AuthArgs, AuthLoginArgs, AuthRemoveArgs, AuthSetArgs, AuthStatusArgs,
    AuthSubcommand, AuthTestArgs, AuthUiArgs, ModelsArgs, ModelsRoleArgs, ModelsSubcommand,
};
use crate::diagnostics::{Diagnostic, ErrorFormat, ExitKind};

#[derive(Serialize)]
struct StatusReport {
    storage_kind: agent_auth::StorageKind,
    storage_label: &'static str,
    providers: Vec<CredentialStatus>,
}

#[derive(Serialize)]
struct TestRow {
    id: String,
    display_name: String,
    key_env: String,
    source: CredentialSource,
    outcome: VerifyOutcome,
}

pub(crate) async fn execute_auth(
    args: AuthArgs,
) -> Result<Option<String>, (Diagnostic, ErrorFormat)> {
    let default_fmt = args.error_format;
    match args.action {
        None => {
            let ui = AuthUiArgs {
                focus: args.focus,
                no_open: args.no_open,
                error_format: default_fmt,
            };
            run_ui(ui).await.map(|()| None)
        }
        Some(AuthSubcommand::Ui(ui)) => run_ui(ui).await.map(|()| None),
        Some(AuthSubcommand::Status(status)) => run_status(&status),
        Some(AuthSubcommand::Set(set)) => run_set(set).await.map(|()| None),
        Some(AuthSubcommand::Remove(rm)) => run_remove(&rm).map(|()| None),
        Some(AuthSubcommand::Test(test)) => run_test(test).await,
        Some(AuthSubcommand::Login(login)) => run_login(login).await.map(|()| None),
        Some(AuthSubcommand::AddEndpoint(add)) => run_add_endpoint(&add).map(|()| None),
    }
}

pub(crate) async fn execute_models(
    args: ModelsArgs,
) -> Result<Option<String>, (Diagnostic, ErrorFormat)> {
    match args.action {
        None => run_models_list(args.provider.as_deref(), args.json, args.error_format).await,
        Some(ModelsSubcommand::Role(role_args)) => run_models_role(&role_args),
    }
}

/// Checks if `failure` is a missing or HTTP-rejected direct provider key in an
/// interactive terminal session and offers to pop open the `runvil auth`
/// browser console pre-focused on that provider. Returns `Some(provider_id)`
/// when the user configured a key and the caller should retry once.
pub(crate) async fn maybe_recover_interactively(
    failure: &HostFailure,
    no_keyring: bool,
    error_format: ErrorFormat,
) -> Option<String> {
    if no_keyring
        || error_format != ErrorFormat::Text
        || !io::stdin().is_terminal()
        || !io::stderr().is_terminal()
    {
        return None;
    }
    let err = failure.error()?;
    let reason = err.facts.get(&ErrorFact::Reason).and_then(Value::as_str)?;
    if !matches!(reason, "provider_auth" | "provider_rejected_key") {
        return None;
    }
    let key_env = err.facts.get(&ErrorFact::Name).and_then(Value::as_str)?;
    let store = CredentialStore::open_default();
    let provider = store.provider(key_env).ok()?;
    let entry = provider.entry().clone();

    if reason == "provider_rejected_key" {
        eprintln!(
            "credential rejected: {} ({}) returned HTTP 401/403.",
            entry.display_name, entry.key_env
        );
    } else {
        eprintln!(
            "credential missing: {} requires `{}`.",
            entry.display_name, entry.key_env
        );
    }
    eprint!(
        "Open Runvil Credentials Console in your browser to configure {} now? [Y/n] ",
        entry.display_name
    );
    let _ = io::stderr().flush();

    let mut reply = String::new();
    if io::stdin().lock().read_line(&mut reply).is_err() {
        return None;
    }
    let trimmed = reply.trim();
    if !trimmed.is_empty()
        && !trimmed.eq_ignore_ascii_case("y")
        && !trimmed.eq_ignore_ascii_case("yes")
    {
        return None;
    }

    let opts = ConsoleOptions {
        focus: Some(entry.id.clone()),
        open_browser: true,
        ..ConsoleOptions::default()
    };
    if run_console(store.clone(), opts).await.is_err() {
        return None;
    }
    let has_key = provider.resolve().ok().and_then(|r| r.key).is_some();
    has_key.then_some(entry.id)
}

async fn run_ui(args: AuthUiArgs) -> Result<(), (Diagnostic, ErrorFormat)> {
    let store = CredentialStore::open_default();
    let options = ConsoleOptions {
        focus: args.focus,
        open_browser: !args.no_open,
        ..ConsoleOptions::default()
    };
    run_console(store, options)
        .await
        .map_err(|err| (map_auth_error(err), args.error_format))
}

fn run_status(args: &AuthStatusArgs) -> Result<Option<String>, (Diagnostic, ErrorFormat)> {
    let store = CredentialStore::open_default();
    let providers = store
        .list_status()
        .map_err(|err| (map_auth_error(err), args.error_format))?;
    if args.json {
        let payload = StatusReport {
            storage_kind: store.storage_kind(),
            storage_label: store.storage_kind().label(),
            providers,
        };
        let text = serde_json::to_string_pretty(&payload).unwrap_or_else(|_| String::from("{}"));
        return Ok(Some(format!("{text}\n")));
    }

    let mut out = String::new();
    let _ = writeln!(out, "keystore: {}", store.storage_kind().label());
    let _ = writeln!(
        out,
        "{:<12} {:<18} {:<24} {:<10} HINT",
        "ID", "PROVIDER", "ENV VAR", "SOURCE"
    );
    for row in &providers {
        let src = match row.source {
            CredentialSource::Env => "env",
            CredentialSource::Keyring => "keyring",
            CredentialSource::Vault => "vault",
            CredentialSource::Memory => "memory",
            CredentialSource::Unset => "unset",
            CredentialSource::Custom => "custom",
        };
        let hint = row.hint.as_deref().unwrap_or("-");
        let _ = writeln!(
            out,
            "{:<12} {:<18} {:<24} {:<10} {hint}",
            row.id, row.display_name, row.key_env, src
        );
    }
    Ok(Some(out))
}

async fn run_set(mut args: AuthSetArgs) -> Result<(), (Diagnostic, ErrorFormat)> {
    let store = CredentialStore::open_default();
    let provider = store
        .provider(&args.provider)
        .map_err(|err| (map_auth_error(err), args.error_format))?;
    let entry = provider.entry().clone();
    // A Hub token is bound to its saved root. If HF_ENDPOINT selects a
    // mirror, save the same root that receives the verification request.
    if entry.key_env == "HF_TOKEN" && args.url.is_none() {
        args.url = Some(
            provider
                .resolve()
                .map_err(|err| (map_auth_error(err), args.error_format))?
                .base_url
                .into(),
        );
    }
    let from_stdin = args.stdin || !io::stdin().is_terminal();
    let prompt = format!(
        "Paste {} ({}) [input hidden]: ",
        entry.display_name, entry.key_env
    );
    let raw = read_secret_line(&prompt, from_stdin)
        .map_err(|err| (map_auth_error(err), args.error_format))?;

    if args.verify {
        let url = match &args.url {
            Some(url) => url.clone(),
            None => provider
                .resolve()
                .map_err(|err| (map_auth_error(err), args.error_format))?
                .base_url
                .into(),
        };
        let outcome = verify_credential(&entry, &raw, &url)
            .await
            .map_err(|err| (map_auth_error(err), args.error_format))?;
        if !outcome.is_valid() {
            return Err((
                Diagnostic::new(
                    ExitKind::Provider,
                    "provider.auth_failed",
                    verify_message(&outcome),
                    "The provider credentials could not be verified.",
                    format!(
                        "Generate a fresh key at {} and retry `runvil auth set {}`.",
                        entry.console_url, entry.id
                    ),
                ),
                args.error_format,
            ));
        }
    }

    let settings_storage = if let Some(custom_url) = args.url.as_deref() {
        provider
            .set_base_url(Some(custom_url))
            .map_err(|err| (map_auth_error(err), args.error_format))?
    } else {
        None
    };
    let key_storage = provider
        .set_key(&raw)
        .map_err(|err| (map_auth_error(err), args.error_format))?;
    eprintln!(
        "saved: {} ({}) stored in {}",
        entry.display_name,
        entry.key_env,
        format_storage_locations(settings_storage, Some(key_storage))
    );
    Ok(())
}

fn run_remove(args: &AuthRemoveArgs) -> Result<(), (Diagnostic, ErrorFormat)> {
    let store = CredentialStore::open_default();
    let provider = store
        .provider(&args.provider)
        .map_err(|err| (map_auth_error(err), args.error_format))?;
    let entry = provider.entry();
    let is_custom = provider.is_custom();
    let removed = if is_custom {
        provider.remove_custom_endpoint()
    } else {
        provider.clear_key()
    }
    .map_err(|err| (map_auth_error(err), args.error_format))?;
    if removed {
        if is_custom {
            eprintln!(
                "removed: custom endpoint `{}` ({})",
                entry.id, entry.key_env
            );
        } else {
            eprintln!("removed: {} ({})", entry.display_name, entry.key_env);
        }
    } else {
        eprintln!(
            "unchanged: no stored key found for {} ({})",
            entry.display_name, entry.key_env
        );
    }
    Ok(())
}

fn run_add_endpoint(args: &AuthAddEndpointArgs) -> Result<(), (Diagnostic, ErrorFormat)> {
    let dialect = match args.dialect.trim().to_ascii_lowercase().as_str() {
        "openai" => Dialect::OpenAi,
        "openai-responses" => Dialect::OpenAiResponses,
        "anthropic" => Dialect::Anthropic,
        "gemini" => Dialect::Gemini,
        other => {
            return Err((
                Diagnostic::new(
                    ExitKind::UsageOrCheck,
                    "auth.invalid_input",
                    format!("unsupported custom endpoint dialect `{other}`"),
                    "Dialect must be openai, openai-responses, anthropic, or gemini.",
                    "Choose a wire dialect with `--dialect`. See `runvil auth add-endpoint --help`.",
                ),
                args.error_format,
            ));
        }
    };
    let secret = if args.stdin {
        Some(read_secret_line("", true).map_err(|err| (map_auth_error(err), args.error_format))?)
    } else {
        None
    };
    let store = CredentialStore::open_default();
    let saved = store
        .upsert_custom_endpoint(
            &args.id,
            args.name.as_deref().unwrap_or(""),
            &args.url,
            dialect,
            secret.as_deref(),
        )
        .map_err(|err| (map_auth_error(err), args.error_format))?;
    eprintln!(
        "saved: custom endpoint `{}` -> {} ({}, use `--model {}/<model>`)",
        saved.entry.id,
        saved.entry.base_url,
        format_storage_locations(Some(saved.settings_storage), saved.key_storage),
        saved.entry.id
    );
    Ok(())
}

fn format_storage_locations(
    settings_storage: Option<agent_auth::StorageKind>,
    key_storage: Option<agent_auth::StorageKind>,
) -> String {
    match (settings_storage, key_storage) {
        (Some(settings), Some(key)) if settings != key => {
            format!("settings in {}, key in {}", settings.label(), key.label())
        }
        (Some(settings), Some(_) | None) => settings.label().to_owned(),
        (None, Some(key)) => key.label().to_owned(),
        (None, None) => String::from("unchanged"),
    }
}

fn render_test_rows(rows: &[TestRow], as_json: bool) -> String {
    if as_json {
        let json = serde_json::to_string_pretty(rows).unwrap_or_else(|_| String::from("[]"));
        return format!("{json}\n");
    }
    if rows.is_empty() {
        return String::from("no configured credentials found (run `runvil auth` to add keys)\n");
    }
    let mut out = String::new();
    for row in rows {
        let tag = if row.outcome.is_valid() { "ok" } else { "FAIL" };
        let _ = writeln!(
            out,
            "[{tag:<4}] {:<16} ({}) - {}",
            row.display_name,
            row.key_env,
            verify_message(&row.outcome)
        );
    }
    out
}

async fn run_test(args: AuthTestArgs) -> Result<Option<String>, (Diagnostic, ErrorFormat)> {
    let store = CredentialStore::open_default();
    let targets: Vec<Provider> = if let Some(query) = args.provider.as_deref() {
        let provider = store
            .provider(query)
            .map_err(|err| (map_auth_error(err), args.error_format))?;
        vec![provider]
    } else {
        store
            .providers()
            .map_err(|err| (map_auth_error(err), args.error_format))?
    };

    let mut rows = Vec::new();
    let mut any_invalid = false;
    for provider in &targets {
        let entry = provider.entry();
        let resolved = match provider.resolve() {
            Ok(resolved) => resolved,
            Err(err) => {
                if args.provider.is_some() {
                    return Err((map_auth_error(err), args.error_format));
                }
                any_invalid = true;
                rows.push(TestRow {
                    id: entry.id.clone(),
                    display_name: entry.display_name.clone(),
                    key_env: entry.key_env.clone(),
                    source: CredentialSource::Unset,
                    outcome: VerifyOutcome::Unreachable {
                        message: err.message,
                    },
                });
                continue;
            }
        };
        let Some(secret) = resolved.key else {
            if args.provider.is_some() {
                return Err((
                    Diagnostic::new(
                        ExitKind::Provider,
                        "provider.auth_failed",
                        format!(
                            "{} (`{}`) is not configured",
                            entry.display_name, entry.key_env
                        ),
                        "The provider credentials are not configured.",
                        format!(
                            "Run `runvil login {}` or `runvil auth set {}` first.",
                            entry.id, entry.id
                        ),
                    ),
                    args.error_format,
                ));
            }
            continue;
        };
        let outcome = verify_credential(entry, secret.expose_secret(), resolved.base_url.url())
            .await
            .map_err(|err| (map_auth_error(err), args.error_format))?;
        if !outcome.is_valid() {
            any_invalid = true;
        }
        rows.push(TestRow {
            id: entry.id.clone(),
            display_name: entry.display_name.clone(),
            key_env: entry.key_env.clone(),
            source: resolved.source,
            outcome,
        });
    }

    let rendered = render_test_rows(&rows, args.json);

    if any_invalid && !args.json {
        eprint!("{rendered}");
        return Err((
            Diagnostic::new(
                ExitKind::Provider,
                "provider.auth_failed",
                "one or more configured API keys failed verification",
                "The provider credentials could not be verified.",
                "Run `runvil auth` to replace rejected credentials.",
            ),
            args.error_format,
        ));
    }
    Ok(Some(rendered))
}

async fn run_login(args: AuthLoginArgs) -> Result<(), (Diagnostic, ErrorFormat)> {
    let entry =
        find_provider(&args.provider).map_err(|err| (map_auth_error(err), args.error_format))?;
    if entry.id != "openrouter" {
        return Err((
            Diagnostic::new(
                ExitKind::UsageOrCheck,
                "auth.oauth_unsupported",
                format!(
                    "`{}` uses dashboard API keys rather than browser OAuth PKCE",
                    entry.display_name
                ),
                "This provider requires an API key created in its web console.",
                format!(
                    "Run `runvil auth --focus {}` (opens {} in one click) or `runvil auth set {}`.",
                    entry.id, entry.console_url, entry.id
                ),
            ),
            args.error_format,
        ));
    }
    let store = CredentialStore::open_default();
    let kind = login_openrouter_pkce(&store, !args.no_open, None, None)
        .await
        .map_err(|err| (map_auth_error(err), args.error_format))?;
    eprintln!(
        "saved: OpenRouter (OPENROUTER_API_KEY) minted and stored in {}",
        kind.label()
    );
    Ok(())
}

fn verify_message(outcome: &VerifyOutcome) -> String {
    match outcome {
        VerifyOutcome::Valid { message }
        | VerifyOutcome::ValidRateLimited { message }
        | VerifyOutcome::InvalidCredentials { message, .. }
        | VerifyOutcome::Unreachable { message } => message.clone(),
    }
}

fn map_auth_error(error: Error) -> Diagnostic {
    let reason = error.facts.get(&ErrorFact::Reason).and_then(Value::as_str);
    match (error.code, reason) {
        (ErrorCode::Canceled, _) => Diagnostic::new(
            ExitKind::Canceled,
            "auth.canceled",
            error.message,
            "Login canceled.",
            "Run `runvil login` to start again.",
        ),
        (ErrorCode::Io, _) => Diagnostic::new(
            ExitKind::Runtime,
            "auth.io_error",
            error.message,
            "Local credential I/O failed.",
            "Check local storage, terminal and socket permissions.",
        ),
        (_, Some("unknown_provider")) => Diagnostic::new(
            ExitKind::UsageOrCheck,
            "auth.unknown_provider",
            error.message,
            "Unknown credential provider identifier.",
            format!(
                "Pass one of the supported providers ({}).",
                catalog()
                    .iter()
                    .map(|e| e.id.as_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
        ),
        (
            ErrorCode::InvalidValue,
            Some(
                "invalid_secret"
                | "invalid_url"
                | "invalid_role"
                | "invalid_endpoint_id"
                | "invalid_config"
                | "empty_secret"
                | "config_too_large"
                | "edit_too_large",
            ),
        ) => Diagnostic::new(
            ExitKind::UsageOrCheck,
            "auth.invalid_input",
            error.message,
            "Invalid credential or provider setting.",
            "Correct the reported setting and retry.",
        ),
        _ => Diagnostic::new(
            ExitKind::Provider,
            "auth.store_error",
            error.message,
            "Credential storage or OAuth exchange failed.",
            "Run `runvil auth status` to inspect your credential store.",
        ),
    }
}

pub(crate) fn render_auth_failure(
    diag: &Diagnostic,
    error_format: ErrorFormat,
    redactor: &Redactor,
) -> ExitCode {
    eprintln!(
        "{}",
        crate::diagnostics::render(diag, error_format, redactor)
    );
    crate::diagnostics::exit_code(diag.exit_kind())
}

async fn run_models_list(
    provider_filter: Option<&str>,
    as_json: bool,
    error_format: ErrorFormat,
) -> Result<Option<String>, (Diagnostic, ErrorFormat)> {
    let store = CredentialStore::open_default();
    let providers = discover_models(&store, provider_filter)
        .await
        .map_err(|err| (map_auth_error(err), error_format))?;
    if as_json {
        let text = serde_json::to_string_pretty(&providers).unwrap_or_else(|_| String::from("[]"));
        return Ok(Some(format!("{text}\n")));
    }
    if providers.is_empty() {
        return Ok(Some(String::from(
            "no configured model providers found (run `runvil login` to add API keys)\n",
        )));
    }
    let mut out = String::new();
    for prov in &providers {
        if let Some(ref err) = prov.error {
            let _ = writeln!(
                out,
                "# {} ({}) - error: {err}",
                prov.display_name, prov.provider_id
            );
            continue;
        }
        let _ = writeln!(
            out,
            "# {} ({} model{})",
            prov.display_name,
            prov.models.len(),
            if prov.models.len() == 1 { "" } else { "s" }
        );
        for m in &prov.models {
            let ctx = m
                .context
                .map_or_else(|| String::from("-"), |c| format!("{c}"));
            let _ = writeln!(out, "  {:<44} kind={:<10} context={ctx}", m.slug, m.kind);
        }
    }
    Ok(Some(out))
}

fn run_models_role(args: &ModelsRoleArgs) -> Result<Option<String>, (Diagnostic, ErrorFormat)> {
    let store = CredentialStore::open_default();
    if let Some(ref role_raw) = args.role {
        let parsed_role =
            parse_role(role_raw).map_err(|err| (map_auth_error(err), args.error_format))?;
        let role = parsed_role.as_str();
        if args.clear {
            store
                .set_role(parsed_role, None)
                .map_err(|err| (map_auth_error(err), args.error_format))?;
            eprintln!("cleared: role `{role}` now inherits `default`");
            return Ok(None);
        }
        if let Some(ref model_slug) = args.model {
            store
                .set_role(parsed_role, Some(model_slug))
                .map_err(|err| (map_auth_error(err), args.error_format))?;
            eprintln!("saved: role `{role}` -> `{model_slug}`");
            return Ok(None);
        }
        let val = store
            .role(parsed_role)
            .map_err(|err| (map_auth_error(err), args.error_format))?;
        if args.json {
            let payload = serde_json::json!({ "role": role, "model": val });
            return Ok(Some(format!("{payload}\n")));
        }
        return Ok(Some(format!(
            "{role}: {}\n",
            val.as_deref().unwrap_or("(inherits default)")
        )));
    }

    let roles = store
        .roles()
        .map_err(|err| (map_auth_error(err), args.error_format))?;
    if args.json {
        let text = serde_json::to_string_pretty(&roles).unwrap_or_else(|_| String::from("{}"));
        return Ok(Some(format!("{text}\n")));
    }
    let mut out = String::new();
    let _ = writeln!(out, "{:<12} MODEL", "ROLE");
    for role in VALID_ROLES {
        let target = roles.get(role).map_or_else(
            || {
                if role == "default" {
                    "(unset)"
                } else {
                    "(inherits default)"
                }
            },
            String::as_str,
        );
        let _ = writeln!(out, "{role:<12} {target}");
    }
    Ok(Some(out))
}

#[cfg(test)]
mod tests {
    use runvil_types::Error;

    use super::{ExitKind, map_auth_error};

    #[test]
    fn canceled_login_reports_cancellation() {
        let diagnostic = map_auth_error(Error::canceled());
        assert_eq!(diagnostic.code(), "auth.canceled");
        assert_eq!(diagnostic.exit_kind(), ExitKind::Canceled);
    }
}
