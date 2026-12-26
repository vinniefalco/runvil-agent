//! Application installation and immutable workspace views.
use super::{
    AgentPromptFinder, Approved, DiscoveredPlugins, Host, ModelOptions, PluginOptions,
    PluginSearchConfig, PromptDiscovery, Redactor, RunRequest, Selection, SharedRuntime, broker,
    default_user_plugin_dir, discover_plugins, sys,
};
use runvil::harness::PromptSet;
use runvil::vfs::{Op, Policy, RealBackend, Verdict, VfsPath, VfsRef, Writability};
use runvil_types::{BoxFuture, Error, SecretString, ToolId};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, BTreeSet},
    fmt, fs,
    path::{Path, PathBuf},
    sync::Arc,
};

impl RunRequest {
    /// Run one Markdown file with the normal include search.
    #[must_use]
    pub fn file(path: impl Into<PathBuf>) -> Self {
        Self {
            prompt: Some(path.into()),
            ..Self::default()
        }
    }

    /// Run complete Markdown in memory. Includes cannot search the filesystem.
    #[must_use]
    pub fn source(markdown: impl Into<String>) -> Self {
        Self {
            origin: Origin::Source(markdown.into()),
            ..Self::file("inline.md")
        }
    }
}

/// Interpretation of the entry name, independent of the project workdir.
#[derive(Clone, Default, PartialEq)]
pub enum Origin {
    /// A standalone file with normal include search.
    #[default]
    File,
    /// A complete Markdown prompt with no implicit disk lookup.
    Source(String),
    /// Open a directory for one CLI invocation.
    Directory(PathBuf),
    /// An already opened collection, retained until this execution finishes.
    Workspace(Workspace),
}
impl fmt::Debug for Origin {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::File => "File",
            Self::Source(_) => "Source",
            Self::Directory(_) => "Directory",
            Self::Workspace(_) => "Workspace",
        })
    }
}

/// Decide once which external services may start for this application.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Startup {
    /// Start configured connections immediately for a daemon or a new run.
    Live,
    /// Check, render help, or play recorded work without loading credentials.
    Offline,
    /// Resolve credentials now but wait for live work before contacting MCP servers.
    Continuation,
}

pub(super) struct Application {
    pub(super) model: ModelOptions,
    pub(super) approved: Arc<Approved>,
    pub(super) host: Arc<Host>,
    servers: Vec<String>,
    mcp_secrets: Vec<SecretString>,
    pub(super) searched_dirs: Vec<PathBuf>,
    pub(super) live: bool,
    rag: super::rag::Settings,
}

impl Application {
    pub(super) fn add_secrets(&self, redactor: &mut Redactor) {
        self.model.add_secrets(redactor);
        for secret in &self.mcp_secrets {
            redactor.add_secret(secret.expose_secret());
        }
    }

    pub(super) fn execution_host(&self, offline: bool) -> Arc<Host> {
        if offline && self.live {
            return Host::builder(Arc::new(PromptSet::new()))
                .with_plugins(self.approved.set.clone())
                .build_with_settings(|p| self.rag.for_plugin(p, true));
        }
        self.host.clone()
    }

    fn defaults(&self) -> BTreeMap<String, String> {
        let mut roles = self.model.stored_role_models.clone();
        if let Some(default) = &self.model.model {
            roles.insert("default".into(), default.clone());
        }
        roles
    }
}

fn error(reason: impl Into<String>) -> Error {
    Error::setup("workspace", reason.into())
}

struct ConfiguredMcp {
    file_servers: serde_json::Map<String, Value>,
    resolved_servers: serde_json::Map<String, Value>,
    secrets: Vec<SecretString>,
}

fn configured_servers(
    credentials: Option<&super::live::CredentialPolicy>,
) -> Result<ConfiguredMcp, Error> {
    #[derive(Deserialize)]
    struct Config {
        #[serde(rename = "mcpServers", deserialize_with = "unique_servers")]
        servers: serde_json::Map<String, Value>,
    }
    if let Some(path) = std::env::var_os("RUNVIL_MCP_CONFIG").map(PathBuf::from) {
        let bytes = fs::read(path).map_err(|_| error("cannot read application mcp.json"))?;
        let file_servers = serde_json::from_slice::<Config>(&bytes)
            .map(|c| c.servers)
            .map_err(|_| error("invalid mcp.json, expected a unique mcpServers object"))?;
        return Ok(ConfiguredMcp {
            file_servers,
            resolved_servers: serde_json::Map::default(),
            secrets: Vec::new(),
        });
    }
    let Some(policy) = credentials.filter(|policy| !policy.no_keyring) else {
        return Ok(ConfiguredMcp {
            file_servers: serde_json::Map::default(),
            resolved_servers: serde_json::Map::default(),
            secrets: Vec::new(),
        });
    };
    let store = match &policy.vault {
        Some(dir) => runvil_keys::KeyStore::open_vault_only(dir.clone()),
        None => runvil_keys::KeyStore::open_default(),
    };
    let resolved = store.resolve_mcp_servers()?;
    let mut resolved_servers = serde_json::Map::new();
    let mut secrets = Vec::new();
    for entry in resolved {
        secrets.extend(entry.secret_values().into_iter().cloned());
        let json = entry.to_json();
        resolved_servers.insert(entry.name, json);
    }
    Ok(ConfiguredMcp {
        file_servers: serde_json::Map::default(),
        resolved_servers,
        secrets,
    })
}

fn unique_servers<'de, D: serde::Deserializer<'de>>(
    d: D,
) -> Result<serde_json::Map<String, Value>, D::Error> {
    struct Unique;
    impl<'de> serde::de::Visitor<'de> for Unique {
        type Value = serde_json::Map<String, Value>;
        fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("unique MCP servers")
        }
        fn visit_map<M: serde::de::MapAccess<'de>>(
            self,
            mut map: M,
        ) -> Result<Self::Value, M::Error> {
            let mut result = serde_json::Map::new();
            while let Some((k, v)) = map.next_entry()? {
                if result.insert(k, v).is_some() {
                    return Err(serde::de::Error::custom("duplicate MCP server"));
                }
            }
            Ok(result)
        }
    }
    d.deserialize_map(Unique)
}

fn install(
    model: ModelOptions,
    plugins: PluginOptions,
    startup: Startup,
    credentials: Option<&super::live::CredentialPolicy>,
) -> Result<Application, Error> {
    let live = startup != Startup::Offline;
    let DiscoveredPlugins {
        files,
        load_builtins,
        searched_dirs,
        ..
    } = discover_plugins(&PluginSearchConfig {
        prompt_dir: None,
        cli_dirs: plugins.dirs,
        cli_files: plugins.files,
        user_dir: default_user_plugin_dir(),
        system_dir: sys::default_system_plugin_dir(),
        allow_user_dir: !plugins.no_default && !plugins.no_user,
        allow_system_dir: !plugins.no_default && !plugins.no_system,
        allow_builtins: !plugins.no_default,
    })?;
    let mut document = serde_json::Map::new();
    let mut servers = Vec::new();
    let mut mcp_secrets = Vec::new();
    if live {
        if startup == Startup::Continuation {
            document.insert("mcpDeferred".into(), Value::Bool(true));
        }
        let configured = configured_servers(credentials)?;
        servers.extend(configured.file_servers.keys().cloned());
        servers.extend(configured.resolved_servers.keys().cloned());
        mcp_secrets = configured.secrets;
        document.insert("mcpServers".into(), Value::Object(configured.file_servers));
        if !configured.resolved_servers.is_empty() {
            document.insert(
                "mcpResolvedServers".into(),
                Value::Object(configured.resolved_servers),
            );
        }
        let providers: serde_json::Map<String, Value> = model
            .endpoints
            .iter()
            .map(|e| {
                (
                    e.id().to_owned(),
                    json!({"base_url":e.base_url().url(),"key":e.key().map(SecretString::expose_secret)}),
                )
            })
            .collect();
        document.insert("providers".into(), Value::Object(providers));
        if let Some((base_url, token)) = &model.hub {
            let mut hub = json!({"base_url":base_url});
            if let Some(token) = token {
                hub["token"] = json!(token.expose_secret());
            }
            document.insert("rag".into(), hub);
        } else if model
            .invalid_endpoint_urls
            .iter()
            .any(|id| id == "huggingface")
        {
            document.insert("rag".into(), json!({"base_url":""}));
        }
        if let Some(search) =
            broker::direct_search(&model, model.search_rps, &mut Redactor::default())?
        {
            document.insert(
                "runvil/web-search".into(),
                serde_json::to_value(search).map_err(|_| error("invalid search configuration"))?,
            );
        }
    }
    let rag = super::rag::Settings::for_process(live);
    if load_builtins {
        rag.configure_startup(&mut document, startup);
    }
    let approved = Selection::new(files, load_builtins)
        .and_then(|s| s.install(document))
        .map_err(|errs| {
            errs.into_iter()
                .next()
                .unwrap_or_else(|| error("installation failed"))
        })?;
    let host = Host::builder(Arc::new(PromptSet::new()))
        .with_plugins(approved.set.clone())
        .build_with_settings(|p| rag.for_plugin(p, false));
    Ok(Application {
        model,
        approved,
        host,
        servers,
        mcp_secrets,
        searched_dirs,
        live,
        rag,
    })
}

impl SharedRuntime {
    pub(super) fn search_rate(&self, requested: Option<f64>) -> Result<Option<f64>, Error> {
        if let Some(app) = self.application.as_ref().filter(|app| app.live) {
            // A running Web Plugin shares its limiter across all requests.
            broker::resolve_search_rps_with(requested, |_| None)?;
            return Ok(app.model.search_rps);
        }
        broker::resolve_search_rps(requested)
    }

    pub(super) fn default_model(&self, request: &ModelOptions) -> Option<String> {
        request.model.clone().or_else(|| {
            if request.role_models.contains_key("default") {
                None
            } else if let Some(app) = &self.application {
                app.model.model.clone()
            } else {
                broker::non_empty_env("RUNVIL_MODEL")
            }
        })
    }

    /// Resolve credentials and install trusted Plugins once, before serving jobs.
    /// Select [`Startup::Offline`] for checks and complete recorded playback.
    /// Run-specific role and model overrides stay on the execution request.
    /// # Errors
    /// No application is published on a store or installation error.
    pub async fn start(
        mut self,
        plugins: PluginOptions,
        mut model: ModelOptions,
        startup: Startup,
    ) -> Result<Self, Error> {
        if self.application.is_some() {
            return Err(error("application already started"));
        }
        model.model = broker::non_empty_env("RUNVIL_MODEL");
        model.role_models.clear();
        let model = if startup == Startup::Offline {
            // Playback can describe the current default without opening the
            // credential store or providing secrets to installed Plugins.
            ModelOptions {
                model: model.model,
                ..ModelOptions::default()
            }
        } else {
            model.search_rps = broker::resolve_search_rps(model.search_rps)?;
            self.resolve_options(model, Redactor::default()).await?
        };
        let credentials = self.credentials.clone();
        let app = tokio::task::spawn_blocking(move || {
            install(model, plugins, startup, credentials.as_ref())
        })
        .await
        .map_err(|_| error("application startup failed"))??;
        self.application = Some(Arc::new(app));
        Ok(self)
    }

    /// Role bindings captured at startup, before workspace or request overrides.
    #[must_use]
    pub fn role_defaults(&self) -> BTreeMap<String, String> {
        self.application
            .as_ref()
            .map(|app| app.defaults())
            .unwrap_or_default()
    }

    /// Read one directory and bind its immutable prompt, Plugin and policy view.
    /// Reopen to see edits. Existing handles and admitted jobs retain their snapshot.
    /// # Errors
    /// Invalid names, configuration, settings or file access fail the entire open.
    pub async fn open_workspace(&self, directory: impl AsRef<Path>) -> Result<Workspace, Error> {
        let app = self
            .application
            .clone()
            .ok_or_else(|| error("start the application before opening a workspace"))?;
        let dir = directory.as_ref().to_owned();
        tokio::task::spawn_blocking(move || open(&app, &dir))
            .await
            .map_err(|_| error("workspace open failed"))?
    }
}

/// Public workspace properties. Contains no prompt text, commands or credentials.
#[derive(Debug, Serialize)]
pub struct WorkspaceInfo {
    /// Directory supplied at open.
    pub directory: PathBuf,
    /// Name of the loaded manifest if one was present.
    pub config: Option<String>,
    /// Sorted filenames accepted as entry names, including helpers.
    pub prompts: Vec<String>,
    /// Merged role bindings before request overrides.
    pub models: BTreeMap<String, String>,
    /// Selected application Plugins.
    pub plugins: Vec<String>,
    /// Selected Pack names. Tools become available during execution.
    pub packs: Vec<String>,
    mcp: Servers,
    /// Explicit grants. An absent table inherits the application's file access.
    pub files: Option<FileGrants>,
}

impl WorkspaceInfo {
    /// Names of permitted MCP servers, independent of current availability.
    #[must_use]
    pub fn servers(&self) -> &[String] {
        &self.mcp.servers
    }
}

/// A reusable collection. Clones share files and attachments, never execution state.
#[derive(Clone)]
pub struct Workspace(Arc<Opened>);
impl fmt::Debug for Workspace {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("Workspace").field(self.info()).finish()
    }
}
impl PartialEq for Workspace {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}
struct Opened {
    explicit_servers: bool,
    info: WorkspaceInfo,
    host: Arc<Host>,
    application: Arc<Application>,
    settings: BTreeMap<String, Value>,
    finder: Arc<AgentPromptFinder>,
    roles: BTreeMap<String, String>,
}
impl Workspace {
    /// Select a filename from [`WorkspaceInfo::prompts`] in this snapshot.
    /// The request keeps the workspace open and validates the name on execution.
    #[must_use]
    pub fn prompt(&self, name: impl Into<PathBuf>) -> RunRequest {
        RunRequest {
            origin: Origin::Workspace(self.clone()),
            ..RunRequest::file(name)
        }
    }

    /// Inspect the same snapshot used by execution without any I/O.
    #[must_use]
    pub fn info(&self) -> &WorkspaceInfo {
        &self.0.info
    }
    pub(super) fn execution_host(&self, offline: bool) -> Result<Arc<Host>, Error> {
        let app = &self.0.application;
        if offline && app.live {
            let mut settings = self.0.settings.clone();
            app.rag.apply(&mut settings, true);
            return Host::builder(self.0.finder.clone())
                .with_plugins(app.approved.set.clone())
                .build_selected(&settings);
        }
        Ok(self.0.host.clone())
    }
    pub(super) fn vfs(&self, path: Option<&Path>) -> Result<Option<VfsRef>, Error> {
        let Some(files) = &self.info().files else {
            return Ok(None);
        };
        let mut builder = VfsRef::builder().policy(files.clone());
        if let Some(workdir) = path {
            let root = workdir
                .canonicalize()
                .map_err(|_| error("invalid workdir"))?;
            for prefix in files.read.iter().chain(&files.write) {
                let path = root.join(prefix);
                let real = path
                    .canonicalize()
                    .map_err(|_| error(format!("missing workdir grant directory {prefix}")))?;
                if !real.starts_with(&root) || real != path {
                    return Err(error(
                        "workspace grant must be a directory inside workdir without links",
                    ));
                }
                let writable = files.write.iter().any(|p| Path::new(prefix).starts_with(p));
                let backend = RealBackend::rooted(real)
                    .map_err(|_| error("invalid workspace grant directory"))?
                    .with_writability(if writable {
                        Writability::ReadWrite
                    } else {
                        Writability::ReadOnly
                    });
                builder = builder.mount(&format!("/{prefix}"), backend);
            }
        } else {
            builder = builder.mount("/", runvil::vfs::MemoryBackend::default());
        }
        Ok(Some(builder.build()))
    }
}

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct Manifest {
    models: BTreeMap<String, String>,
    plugins: Option<Plugins>,
    mcp: Option<Servers>,
    files: Option<FileGrants>,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Plugins {
    enable: Vec<String>,
}
#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Servers {
    servers: Vec<String>,
}
/// File permissions applied to a run inside its own workdir or memory filesystem.
#[derive(Clone, Default, Debug, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct FileGrants {
    /// Read-only virtual directory prefixes relative to the project root.
    pub read: Vec<String>,
    /// Read-write virtual directory prefixes relative to the project root.
    pub write: Vec<String>,
}
impl Policy for FileGrants {
    fn check(&self, op: Op, path: &VfsPath) -> Verdict {
        let path = Path::new(path.as_str().trim_start_matches('/'));
        if self.write.iter().any(|p| path.starts_with(p))
            || (matches!(
                op,
                Op::Read | Op::Exists | Op::Glob | Op::List | Op::Stat | Op::ReadLink
            ) && self.read.iter().any(|p| path.starts_with(p)))
        {
            Verdict::Allow
        } else {
            Verdict::Deny("outside workspace file grants".into())
        }
    }
}

fn sorted(mut list: Vec<String>) -> Result<Vec<String>, Error> {
    list.sort();
    if list.windows(2).any(|pair| pair[0] == pair[1]) {
        return Err(error("duplicate workspace setting"));
    }
    Ok(list)
}

fn manifest(text: Option<&String>) -> Result<Manifest, Error> {
    let mut config: Manifest = toml::from_str(text.map_or("", String::as_str)).map_err(|e| {
        error(format!(
            "invalid runvil.toml at byte {}",
            e.span().map_or(0, |s| s.start)
        ))
    })?;
    broker::parse_role_entries(&config.models)?;
    for (role, value) in &config.models {
        if role != &role.trim().to_lowercase() || broker::direct_parts(value).is_none() {
            return Err(error(format!("expected endpoint/model for {role}")));
        }
    }
    if let Some(files) = &mut config.files {
        for list in [&mut files.read, &mut files.write] {
            *list = sorted(std::mem::take(list))?;
            for name in list.iter() {
                if name.contains(['\\', ':', '\0'])
                    || name.split('/').any(|part| {
                        part.is_empty() || part == "." || part == ".." || part.ends_with([' ', '.'])
                    })
                {
                    return Err(error(
                        "file grants require relative directory names without traversal",
                    ));
                }
            }
        }
        files.read.retain(|path| !files.write.contains(path));
    }
    Ok(config)
}

fn read_files(dir: &Path) -> Result<BTreeMap<String, String>, Error> {
    let mut names = BTreeSet::new();
    let mut files = BTreeMap::new();
    let mut total = 0u64;
    for item in fs::read_dir(dir).map_err(|_| error("cannot read workspace directory"))? {
        let item = item.map_err(|_| error("cannot read workspace entry"))?;
        let name = item
            .file_name()
            .into_string()
            .map_err(|_| error("workspace file name must be UTF-8"))?;
        if !Path::new(&name)
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("md"))
            && name != "runvil.toml"
        {
            continue;
        }
        let path = item.path();
        let meta =
            fs::symlink_metadata(&path).map_err(|_| error("cannot inspect workspace entry"))?;
        if meta.is_dir() {
            continue;
        }
        if !meta.is_file()
            || name.contains(['/', '\\', ':'])
            || name.chars().any(char::is_control)
            || !names.insert(name.to_lowercase())
        {
            return Err(error(
                "workspace entries must be unique regular files without links",
            ));
        }
        total = total.saturating_add(meta.len());
        if files.len() >= 1024 || total > 16 * 1024 * 1024 || name.len() > 255 {
            return Err(error(
                "workspace exceeds 1024 files, 255-byte names or 16 MiB",
            ));
        }
        let text = fs::read_to_string(&path)
            .map_err(|_| error(format!("cannot read UTF-8 workspace entry {name}")))?;
        files.insert(name, text);
    }
    Ok(files)
}

fn open(app: &Arc<Application>, dir: &Path) -> Result<Workspace, Error> {
    let mut files = read_files(dir)?;
    let toml = files.remove("runvil.toml");
    let config = manifest(toml.as_ref())?;
    let prompts: Vec<_> = files.keys().cloned().collect();
    let first = prompts
        .first()
        .ok_or_else(|| error("workspace needs at least one .md file"))?;
    let finder = AgentPromptFinder::archived(first.clone(), files)?.finder;
    let plugins = sorted(config.plugins.map_or_else(
        || {
            app.approved
                .active
                .iter()
                .map(|p| p.name().to_string())
                .collect()
        },
        |p| p.enable,
    ))?;
    let mut settings: BTreeMap<_, _> = plugins.iter().map(|p| (p.clone(), json!({}))).collect();
    let mut servers = Vec::new();
    let explicit_servers = config.mcp.is_some();
    if let Some(selection) = config.mcp {
        servers = sorted(selection.servers)?;
        if app.live && servers.iter().any(|s| !app.servers.contains(s)) {
            return Err(error("workspace names an unconfigured MCP server"));
        }
        let slot = settings
            .get_mut("mcp")
            .ok_or_else(|| error("workspace must enable mcp to select servers"))?;
        *slot = json!({"servers":servers});
    } else if settings.contains_key("mcp") {
        servers.clone_from(&app.servers);
    }
    app.rag.apply(&mut settings, false);
    let host = Host::builder(finder.clone())
        .with_plugins(app.approved.set.clone())
        .build_selected(&settings)?;
    let mut models = app.defaults();
    models.extend(config.models.clone());
    let info = WorkspaceInfo {
        directory: dir.to_owned(),
        config: toml.map(|_| "runvil.toml".into()),
        prompts,
        models,
        plugins,
        packs: super::collect_pack_fqns(&host),
        mcp: Servers { servers },
        files: config.files,
    };
    Ok(Workspace(Arc::new(Opened {
        explicit_servers,
        info,
        host,
        application: app.clone(),
        settings,
        finder,
        roles: config.models,
    })))
}

pub(super) async fn resolve(
    runtime: &SharedRuntime,
    request: &mut RunRequest,
    discovery: &mut Option<PromptDiscovery>,
) -> Result<(), Error> {
    if let Origin::Directory(path) = &request.origin {
        request.origin = Origin::Workspace(runtime.open_workspace(path).await?);
    }
    if matches!(request.origin, Origin::File) {
        return Ok(());
    }
    if !request.include_dirs.is_empty() {
        return Err(error(
            "include directories require a standalone prompt file",
        ));
    }
    if let Origin::Source(source) = &request.origin {
        let name = "inline.md".to_owned();
        *discovery = Some(AgentPromptFinder::archived(
            name.clone(),
            BTreeMap::from([(name, source.clone())]),
        )?);
    } else if let Origin::Workspace(ws) = &request.origin {
        if !runtime
            .application
            .as_ref()
            .is_some_and(|app| Arc::ptr_eq(app, &ws.0.application))
        {
            return Err(error("workspace belongs to another application"));
        }
        if discovery.is_none() {
            let name = request
                .prompt
                .as_deref()
                .and_then(Path::to_str)
                .ok_or_else(|| error("missing workspace prompt name"))?;
            if !ws.info().prompts.iter().any(|p| p == name) {
                return Err(error(format!(
                    "unknown workspace prompt. Choose one of {}",
                    ws.info().prompts.join(", ")
                )));
            }
            *discovery = Some(PromptDiscovery {
                entry_name: name.into(),
                prompt_display: name.into(),
                finder: ws.0.finder.clone(),
                searched_dirs: vec![],
                warnings: vec![],
            });
        }
        for (role, target) in &ws.0.roles {
            if role != "default" || request.model.model.is_none() {
                request
                    .model
                    .role_models
                    .entry(role.clone())
                    .or_insert_with(|| target.clone());
            }
        }
    }
    Ok(())
}

pub(super) fn grants(origin: &Origin) -> Value {
    if let Origin::Workspace(ws) = origin {
        let info = ws.info();
        json!({"plugins":info.plugins,"mcp":ws.0.explicit_servers.then_some(&info.mcp),"files":info.files})
    } else {
        Value::Null
    }
}

pub(super) struct Offline;
impl runvil::harness::LiveServices for Offline {
    fn prepare_tool<'a>(&'a self, tool: &'a ToolId) -> BoxFuture<'a, Result<(), Error>> {
        Box::pin(async move {
            if tool.pack().to_string() == "mcp" || tool.to_string() == "web/search" {
                return Err(Error::unavailable());
            }
            Ok(())
        })
    }
}
