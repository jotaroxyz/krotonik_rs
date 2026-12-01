use std::any::{Any, TypeId};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use tokio::sync::RwLock;

use crate::commands::Commands;
use crate::commands::dispatch::Cooldowns;
use crate::config::Config;
use crate::modules::{GatewayEvents, Modules};

/// Process-wide state shared by the gateway handlers, commands and startup.
pub struct App {
    pub config: Arc<Config>,
    pub modules: Arc<Modules>,
    pub commands: Commands,
    pub cooldowns: Mutex<Cooldowns>,
    hooks: RwLock<Vec<Arc<dyn GatewayEvents>>>,
    services: RwLock<HashMap<TypeId, Arc<dyn Any + Send + Sync>>>,
}

impl App {
    pub fn new(config: Config, modules: Arc<Modules>, commands: Commands) -> Self {
        Self {
            config: Arc::new(config),
            modules,
            commands,
            cooldowns: Mutex::new(Cooldowns::default()),
            hooks: RwLock::new(Vec::new()),
            services: RwLock::new(HashMap::new()),
        }
    }

    pub async fn subscribe(&self, hook: Arc<dyn GatewayEvents>) {
        self.hooks.write().await.push(hook);
    }

    pub async fn unsubscribe(&self, hook: &Arc<dyn GatewayEvents>) {
        self.hooks
            .write()
            .await
            .retain(|known| !Arc::ptr_eq(known, hook));
    }

    pub async fn hooks(&self) -> Vec<Arc<dyn GatewayEvents>> {
        self.hooks.read().await.clone()
    }

    /// Publishes a module service for other modules and commands.
    pub async fn provide<T: Any + Send + Sync>(&self, service: Arc<T>) {
        self.services
            .write()
            .await
            .insert(TypeId::of::<T>(), service);
    }

    pub async fn service<T: Any + Send + Sync>(&self) -> Option<Arc<T>> {
        self.services
            .read()
            .await
            .get(&TypeId::of::<T>())
            .and_then(|service| service.clone().downcast::<T>().ok())
    }
}
