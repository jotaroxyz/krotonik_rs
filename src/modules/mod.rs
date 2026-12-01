//! Module registry.
//!
//! Mirrors `src/handlers/modules.ts`: modules declare dependencies and a staging point
//! (`post_ready`), are initialised in dependency order, and shut down in reverse
//! initialisation order with `logger` and `storage` last.

pub mod discord_log;
pub mod google;
pub mod level_system;
pub mod reaction_roles;
pub mod storage;
pub mod track_upload;

use std::collections::HashSet;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Result, anyhow, bail};
use serenity::all::{Message, Reaction, VoiceState};
use serenity::cache::Cache;
use serenity::{async_trait, http::Http};

use crate::app::App;
use crate::logger::{self, root};

pub struct BotContext {
    pub app: Arc<App>,
    pub http: Arc<Http>,
    pub cache: Arc<Cache>,
}

impl BotContext {
    pub fn new(app: Arc<App>, http: Arc<Http>, cache: Arc<Cache>) -> Self {
        Self { app, http, cache }
    }
}

/// Gateway events forwarded to subscribed modules. serenity has one handler struct, so
/// modules receive events here instead of registering listeners themselves.
#[async_trait]
pub trait GatewayEvents: Send + Sync {
    async fn message(&self, _message: &Message) {}
    async fn voice_state_update(&self, _old: Option<&VoiceState>, _new: &VoiceState) {}
    async fn reaction_add(&self, _reaction: &Reaction) {}
    async fn reaction_remove(&self, _reaction: &Reaction) {}
}

#[async_trait]
pub trait Module: Send + Sync {
    fn name(&self) -> &'static str;
    fn version(&self) -> Option<&'static str> {
        None
    }
    fn dependencies(&self) -> &'static [&'static str] {
        &[]
    }
    /// Initialised after the gateway reports ready.
    fn post_ready(&self) -> bool {
        false
    }
    async fn initialize(&self, ctx: &BotContext) -> Result<()> {
        let _ = ctx;
        Ok(())
    }
    async fn shutdown(&self, ctx: &BotContext) -> Result<()> {
        let _ = ctx;
        Ok(())
    }
}

pub struct Modules {
    ordered: Vec<Arc<dyn Module>>,
    initialized: Mutex<Vec<String>>,
}

impl Modules {
    /// Rejects duplicates, missing dependencies and cycles, then topologically sorts.
    pub fn new(input: Vec<Arc<dyn Module>>) -> Result<Self> {
        let mut by_name: Vec<&Arc<dyn Module>> = Vec::with_capacity(input.len());
        for module in &input {
            if by_name.iter().any(|known| known.name() == module.name()) {
                bail!("Duplicate module: {}", module.name());
            }
            by_name.push(module);
        }

        let mut sorted: Vec<Arc<dyn Module>> = Vec::with_capacity(input.len());
        let mut visiting: HashSet<&'static str> = HashSet::new();
        let mut visited: HashSet<&'static str> = HashSet::new();

        fn visit(
            name: &'static str,
            by_name: &[&Arc<dyn Module>],
            visiting: &mut HashSet<&'static str>,
            visited: &mut HashSet<&'static str>,
            sorted: &mut Vec<Arc<dyn Module>>,
        ) -> Result<()> {
            if visited.contains(name) {
                return Ok(());
            }
            if !visiting.insert(name) {
                bail!("Circular module dependency: {name}");
            }
            let module = by_name
                .iter()
                .find(|module| module.name() == name)
                .copied()
                .ok_or_else(|| anyhow!("Missing module dependency: {name}"))?;
            for dependency in module.dependencies() {
                visit(dependency, by_name, visiting, visited, sorted)?;
            }
            visiting.remove(name);
            visited.insert(name);
            sorted.push(Arc::clone(module));
            Ok(())
        }

        for module in &by_name {
            visit(
                module.name(),
                &by_name,
                &mut visiting,
                &mut visited,
                &mut sorted,
            )?;
        }
        Ok(Self {
            ordered: sorted,
            initialized: Mutex::new(Vec::new()),
        })
    }

    pub fn names(&self) -> Vec<String> {
        self.ordered
            .iter()
            .map(|module| module.name().to_string())
            .collect()
    }

    fn is_initialized(&self, name: &str) -> bool {
        self.initialized
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .iter()
            .any(|known| known == name)
    }

    /// Initialises either the pre-ready modules or (once) the `post_ready` ones, and every
    /// module that inherits the deferral through a dependency.
    pub async fn initialize(&self, ctx: &BotContext, post_ready: bool) -> Result<()> {
        let log = root().scope("handlers/modules");
        let mut deferred: HashSet<&'static str> = HashSet::new();

        for module in &self.ordered {
            if module.post_ready()
                || module
                    .dependencies()
                    .iter()
                    .any(|dependency| deferred.contains(dependency))
            {
                deferred.insert(module.name());
            }
            if deferred.contains(module.name()) != post_ready {
                continue;
            }
            if self.is_initialized(module.name()) {
                continue;
            }
            for dependency in module.dependencies() {
                if !self.is_initialized(dependency) {
                    bail!(
                        "Module {} depends on {} which is not loaded",
                        module.name(),
                        dependency
                    );
                }
            }

            match module.initialize(ctx).await {
                Ok(()) => {
                    self.initialized
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner())
                        .push(module.name().to_string());
                    match module.version() {
                        Some(version) => {
                            log.info(format!("Loaded module: {} v{version}", module.name()))
                        }
                        None => log.info(format!("Loaded module: {}", module.name())),
                    }
                }
                Err(error) => {
                    if let Err(cleanup) = module.shutdown(ctx).await {
                        log.error_with(
                            format!("Partial initialization cleanup failed: {}", module.name()),
                            cleanup,
                        );
                    }
                    return Err(
                        error.context(format!("Failed to initialize module {}", module.name()))
                    );
                }
            }
        }

        log.info(format!(
            "Modules loaded: {}",
            self.initialized
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .len()
        ));
        Ok(())
    }

    /// Reverse initialisation order, storage and logger last, then drain the log mirror.
    pub async fn shutdown(&self, ctx: &BotContext) {
        let log = root().scope("discord");
        let order: Vec<String> = self
            .initialized
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();

        for name in order.iter().rev() {
            if name == "storage" || name == "logger" {
                continue;
            }
            self.stop(name, ctx, &log).await;
        }
        self.stop("logger", ctx, &log).await;
        logger::close_log_sink(Duration::from_secs(2)).await;
        self.stop("storage", ctx, &log).await;
    }

    async fn stop(&self, name: &str, ctx: &BotContext, log: &logger::Logger) {
        let Some(module) = self
            .ordered
            .iter()
            .find(|module| module.name() == name)
            .cloned()
        else {
            return;
        };
        if !self.is_initialized(name) {
            return;
        }
        if let Err(error) = module.shutdown(ctx).await {
            log.error_with(format!("Module shutdown failed: {name}"), error);
        }
        self.initialized
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .retain(|known| known != name);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, Ordering};

    struct Fake {
        name: &'static str,
        dependencies: &'static [&'static str],
        post_ready: bool,
        initialized: Arc<AtomicBool>,
    }

    impl Fake {
        fn new(name: &'static str, dependencies: &'static [&'static str]) -> Self {
            Self {
                name,
                dependencies,
                post_ready: false,
                initialized: Arc::new(AtomicBool::new(false)),
            }
        }
    }

    #[async_trait]
    impl Module for Fake {
        fn name(&self) -> &'static str {
            self.name
        }
        fn dependencies(&self) -> &'static [&'static str] {
            self.dependencies
        }
        fn post_ready(&self) -> bool {
            self.post_ready
        }
        async fn initialize(&self, _ctx: &BotContext) -> Result<()> {
            self.initialized.store(true, Ordering::SeqCst);
            Ok(())
        }
    }

    fn names(modules: &Modules) -> Vec<String> {
        modules
            .ordered
            .iter()
            .map(|m| m.name().to_string())
            .collect()
    }

    #[test]
    fn sorts_dependencies_before_dependents() {
        let modules = Modules::new(vec![
            Arc::new(Fake::new("voice", &["storage", "google"])),
            Arc::new(Fake::new("google", &["storage"])),
            Arc::new(Fake::new("storage", &[])),
        ])
        .expect("valid registry");
        assert_eq!(names(&modules), ["storage", "google", "voice"]);
    }

    #[test]
    fn rejects_duplicates_missing_and_cycles() {
        let error = Modules::new(vec![
            Arc::new(Fake::new("a", &[])),
            Arc::new(Fake::new("a", &[])),
        ])
        .err()
        .expect("duplicate");
        assert!(error.to_string().contains("Duplicate module"));

        let error = Modules::new(vec![Arc::new(Fake::new("a", &["missing"]))])
            .err()
            .expect("missing");
        assert!(error.to_string().contains("Missing module dependency"));

        let error = Modules::new(vec![
            Arc::new(Fake::new("a", &["b"])),
            Arc::new(Fake::new("b", &["a"])),
        ])
        .err()
        .expect("cycle");
        assert!(error.to_string().contains("Circular"));
    }
}
