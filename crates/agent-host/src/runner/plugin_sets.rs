//! Application-owned loads, ordered selections and explicitly scoped Hosts.

use std::any::TypeId;
use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock, PoisonError};

use runvil::harness::{
    Plugin, PluginInfo, PluginReport, PluginSource, PromptSet, load_plugin, load_plugin_file,
};
use runvil::plugin::Pack;
use runvil::{Host, PluginSet};
use runvil_types::{Error, ErrorCode, ErrorFact, make_failure_error, with_fact};
use serde_json::Value;

use super::{CLI_DOC_PACK, CliDocPack, SharedRuntime};
use crate::plugins::DiscoveredPluginFile;

#[cfg(test)]
mod tests;

#[derive(Clone, PartialEq, Eq, PartialOrd, Ord)]
pub(super) struct Selection {
    files: Vec<DiscoveredPluginFile>,
    load_builtins: bool,
}

impl Selection {
    pub(super) fn install(
        &self,
        credentials: serde_json::Map<String, Value>,
    ) -> Result<Arc<Approved>, Vec<Error>> {
        let mut builder = PluginSet::builder().with_credentials(credentials);
        let mut paths = BTreeSet::new();
        for file in &self.files {
            if !paths.insert(&file.path) {
                return Err(vec![Error::setup("plugins", "duplicate Plugin path")]);
            }
            builder = builder.with_plugin_file(&file.path);
        }
        if self.load_builtins {
            builder = builder
                .with_plugin(runvil_plugin_sdk::entry::<std_plugin::Std>)
                .with_plugin(runvil_plugin_sdk::entry::<web_plugin::Web>)
                .with_plugin(runvil_plugin_sdk::entry::<urls_plugin::Urls>)
                .with_plugin(runvil_plugin_sdk::entry::<lexical_plugin::Lexical>)
                .with_plugin(runvil_plugin_sdk::entry::<mcp_plugin::Mcp>)
                .with_plugin(runvil_plugin_sdk::entry::<rag_plugin::Rag>);
        }
        let (set, reports) = builder.build();
        let (active, warnings) = inspect_reports(&reports, self, false)?;
        let stateless_slots = set
            .plugins()
            .iter()
            .enumerate()
            .filter(|(_, p)| {
                matches!(p.source(), PluginSource::Linked)
                    && matches!(p.name(), "std" | "web" | "urls" | "lexical")
            })
            .map(|(slot, _)| slot)
            .collect();
        Ok(Arc::new(Approved {
            set,
            stateless_slots,
            active,
            warnings,
        }))
    }

    // Discovery has already applied the allowlist and assigned precedence.
    // Open the same canonical path that we use for the cache key.
    pub(super) fn new(
        mut files: Vec<DiscoveredPluginFile>,
        load_builtins: bool,
    ) -> Result<Self, Vec<Error>> {
        let mut failures = Vec::new();
        for file in &mut files {
            match file.path.canonicalize() {
                Ok(path) => file.path = path,
                Err(cause) => {
                    let err = make_failure_error(
                        ErrorCode::PluginLoadFailed,
                        format!("cannot resolve plugin {}: {cause}", file.path.display()),
                    );
                    let err = with_fact(err, ErrorFact::Reason, "open");
                    failures.push(with_fact(
                        err,
                        ErrorFact::Path,
                        file.path.to_string_lossy().into_owned(),
                    ));
                }
            }
        }
        if failures.is_empty() {
            Ok(Self {
                files,
                load_builtins,
            })
        } else {
            Err(failures)
        }
    }
}

#[derive(Clone, PartialEq, Eq, PartialOrd, Ord)]
enum Identity {
    Library(PathBuf),
    Linked(TypeId),
}

struct Version {
    number: String,
    library: Option<PathBuf>,
}

impl Version {
    fn describe(&self) -> String {
        let source = self
            .library
            .as_ref()
            .map_or_else(|| String::from("linked"), |path| path.display().to_string());
        format!("{} ({source})", self.number)
    }
}

pub(super) struct Approved {
    pub(super) set: Arc<PluginSet>,
    pub(super) stateless_slots: BTreeSet<usize>,
    pub(super) active: Vec<PluginInfo>,
    pub(super) warnings: Vec<String>,
}

type Slots<K, V, E> = Mutex<BTreeMap<K, Arc<OnceLock<Result<Arc<V>, E>>>>>;

// Only the first caller initializes a given slot. The map is unlocked while
// loading foreign code. Share a failure with waiters but allow a later retry.
fn cached<K: Ord + Clone, V, E: Clone>(
    slots: &Slots<K, V, E>,
    key: &K,
    init: impl FnOnce() -> Result<Arc<V>, E>,
) -> Result<Arc<V>, E> {
    let slot = slots
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .entry(key.clone())
        .or_default()
        .clone();
    let result = slot.get_or_init(init);
    if result.is_err() {
        let mut map = slots.lock().unwrap_or_else(PoisonError::into_inner);
        if map
            .get(key)
            .is_some_and(|current| Arc::ptr_eq(current, &slot))
        {
            map.remove(key);
        }
    }
    result.clone()
}

#[derive(Default)]
pub(super) struct PluginSets {
    loads: Slots<Identity, Plugin, Error>,
    versions: Mutex<BTreeMap<String, Version>>,
    // The CLI documentation Pack must never become executable.
    selections: Slots<(Selection, bool), Approved, Vec<Error>>,
}

// Plugin teardown can block or shut down a private runtime (notably Web).
// Move the owned maps out before scheduling any detach or unload callbacks.
fn retire<T: Send + 'static>(owned: T) {
    if let Ok(runtime) = tokio::runtime::Handle::try_current() {
        runtime.spawn_blocking(move || drop(owned));
    }
}

impl Drop for PluginSets {
    fn drop(&mut self) {
        retire((
            std::mem::take(&mut self.selections),
            std::mem::take(&mut self.loads),
        ));
    }
}

impl PluginSets {
    fn load(
        &self,
        id: &Identity,
        init: impl FnOnce() -> Result<Arc<Plugin>, Error>,
    ) -> Result<Arc<Plugin>, Error> {
        cached(&self.loads, id, init)
    }

    // Check every load, including shadowed Packs. A rejected selection keeps
    // its loads for reuse but cannot choose a version for another caller.
    fn approve_versions(
        &self,
        reports: &[PluginReport],
        selection: &Selection,
    ) -> Result<(), Vec<Error>> {
        let mut versions = self.versions.lock().unwrap_or_else(PoisonError::into_inner);
        let mut pending = BTreeMap::new();
        // Each file and linked step contributes one Plugin. The native CLI
        // documentation step contributes only a Pack.
        for (index, plugin) in reports.iter().flat_map(PluginReport::plugins).enumerate() {
            let name = plugin.name();
            let candidate = Version {
                number: plugin.version().to_owned(),
                library: selection.files.get(index).map(|file| file.path.clone()),
            };
            let Some(winner) = versions.get(name).or_else(|| pending.get(name)) else {
                pending.insert(name.to_owned(), candidate);
                continue;
            };
            if winner.number != candidate.number {
                let error = make_failure_error(
                    ErrorCode::PluginLoadFailed,
                    format!(
                        "conflicting versions of plugin {name}: {} and {}",
                        winner.describe(),
                        candidate.describe()
                    ),
                );
                let mut error = with_fact(error, ErrorFact::Name, name);
                if let Some(path) = candidate.library.as_ref().or(winner.library.as_ref()) {
                    error = with_fact(error, ErrorFact::Path, path.to_string_lossy().into_owned());
                }
                return Err(vec![with_fact(error, ErrorFact::Reason, "duplicate")]);
            }
        }
        versions.extend(pending);
        Ok(())
    }

    fn linked<P: runvil_plugin_sdk::Plugin>(&self) -> Result<Arc<Plugin>, Error> {
        self.load(&Identity::Linked(TypeId::of::<P>()), || {
            load_plugin(runvil_plugin_sdk::entry::<P>)
        })
    }

    pub(super) fn select(
        &self,
        selection: &Selection,
        docs: bool,
    ) -> Result<Arc<Approved>, Vec<Error>> {
        cached(&self.selections, &(selection.clone(), docs), || {
            let mut builder = PluginSet::builder();
            if docs {
                builder = builder.with_rust_plugin(|registry| {
                    registry.insert(CLI_DOC_PACK, |_: &runvil_types::PackId| {
                        Ok(Arc::new(CliDocPack) as Arc<dyn Pack>)
                    })
                });
            }
            let mut loads: Vec<_> = selection
                .files
                .iter()
                .map(|file| {
                    self.load(&Identity::Library(file.path.clone()), || {
                        load_plugin_file(&file.path)
                    })
                })
                .collect();
            if selection.load_builtins {
                loads.extend([
                    self.linked::<std_plugin::Std>(),
                    self.linked::<web_plugin::Web>(),
                    self.linked::<urls_plugin::Urls>(),
                    self.linked::<lexical_plugin::Lexical>(),
                    self.linked::<rag_plugin::Rag>(),
                ]);
            }
            let mut failures = Vec::new();
            for result in &loads {
                match result {
                    Ok(plugin) => builder = builder.with_loaded_plugin(Arc::clone(plugin)),
                    Err(error) => failures.push(error.clone()),
                }
            }
            if !failures.is_empty() {
                return Err(failures);
            }
            let (set, reports) = builder.build();
            let (active, warnings) = inspect_reports(&reports, selection, docs)?;
            self.approve_versions(&reports, selection)?;
            // The four stateless linked implementations opt in. RAG restores
            // state separately through the replay observer. The set
            // deduplicates handles, so match its slots by allocation rather
            // than by registration order, Plugin name, version or Pack id.
            let shipped = &loads[selection.files.len()..];
            let stateless_slots = set
                .plugins()
                .iter()
                .enumerate()
                .filter(|(_, plugin)| {
                    matches!(plugin.source(), PluginSource::Linked)
                        && plugin.name() != "rag"
                        && shipped
                            .iter()
                            .flatten()
                            .any(|known| Arc::ptr_eq(known, plugin))
                })
                .map(|(slot, _)| slot)
                .collect();
            Ok(Arc::new(Approved {
                set,
                stateless_slots,
                active,
                warnings,
            }))
        })
    }
}

fn inspect_reports(
    reports: &[PluginReport],
    selection: &Selection,
    docs: bool,
) -> Result<(Vec<PluginInfo>, Vec<String>), Vec<Error>> {
    let mut active = Vec::new();
    let mut failures = Vec::new();
    let mut warnings = Vec::new();
    let mut tiers = BTreeMap::new();
    let mut reports = reports.iter();
    if docs && let Some(cli) = reports.next() {
        failures.extend_from_slice(cli.failures());
    }
    for (index, report) in reports.enumerate() {
        let tier = selection.files.get(index).map(|file| file.tier);
        let mut shadowed = false;
        for error in report.failures() {
            let conflict = error.code == ErrorCode::PluginLoadFailed
                && error.facts.get(&ErrorFact::Reason).and_then(Value::as_str) == Some("pack");
            if conflict && tier.is_none() {
                shadowed = true;
            } else if conflict
                && let Some(tier) = tier
                && let Some(plugin) = report.plugins().iter().find(|plugin| {
                    tiers
                        .get(plugin.name())
                        .is_some_and(|winner| *winner < tier)
                })
            {
                shadowed = true;
                warnings.push(format!(
                    "shadowed duplicate plugin {:?} from lower-priority search tier",
                    plugin.name()
                ));
            } else {
                failures.push(error.clone());
            }
        }
        for plugin in report.plugins() {
            if !shadowed {
                if let Some(tier) = tier {
                    tiers.entry(plugin.name()).or_insert(tier);
                }
                active.push(plugin.clone());
            }
        }
    }
    if failures.is_empty() {
        Ok((active, warnings))
    } else {
        Err(failures)
    }
}

// The allocation is the scope identity. Its private map supplies the other
// half of the Host key, so external clients cannot choose another scope's ID.
type HostCache = BTreeMap<(Selection, super::rag::Settings), Arc<OnceLock<Arc<Host>>>>;
pub(super) struct HostScopeId(Mutex<Option<HostCache>>);

impl Drop for HostScopeId {
    fn drop(&mut self) {
        if let Some(hosts) = self
            .0
            .get_mut()
            .unwrap_or_else(PoisonError::into_inner)
            .take()
        {
            retire(hosts);
        }
    }
}

impl SharedRuntime {
    /// Opens a fresh Host scope for a trusted caller. Clones share this scope.
    /// The original runtime continues to share only application state.
    #[must_use]
    pub fn open_host_scope(&self) -> Self {
        let mut scoped = self.clone();
        scoped.scope = Some(Arc::new(HostScopeId(Mutex::new(Some(HostCache::new())))));
        scoped
    }

    /// Retires this scope across all clones. Active runs retain their Hosts.
    /// Dropping the last clone also releases its cached Hosts.
    pub fn close_host_scope(&self) {
        if let Some(scope) = &self.scope {
            let retired = scope
                .0
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .take();
            if let Some(hosts) = retired {
                retire(hosts);
            }
        }
    }

    pub(super) fn check_scope(&self) -> Result<(), Error> {
        if let Some(scope) = &self.scope
            && scope
                .0
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .is_none()
        {
            return Err(Error::setup("host_scope", "Host scope is closed"));
        }
        Ok(())
    }

    #[cfg(test)]
    pub(super) fn host_for(
        &self,
        key: &Selection,
    ) -> Result<(Arc<Host>, Arc<Approved>), Vec<Error>> {
        self.host_for_policy(key, false)
    }

    pub(super) fn host_for_policy(
        &self,
        key: &Selection,
        downloads: bool,
    ) -> Result<(Arc<Host>, Arc<Approved>), Vec<Error>> {
        self.check_scope().map_err(|error| vec![error])?;
        let approved = self.plugins.select(key, false)?;
        let config = super::rag::Settings::for_process(downloads);
        let attach = || {
            Host::builder(Arc::new(PromptSet::new()))
                .with_plugins(approved.set.clone())
                .build_with_settings(|p| config.for_plugin(p, false))
        };
        let Some(scope) = &self.scope else {
            return Ok((attach(), approved));
        };
        let slot = scope
            .0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .as_mut()
            .ok_or_else(|| vec![Error::setup("host_scope", "Host scope is closed")])?
            .entry((key.clone(), config.clone()))
            .or_default()
            .clone();
        Ok((slot.get_or_init(attach).clone(), approved))
    }
}
