use std::sync::Arc;

use crate::config::Config;
use crate::modules::Modules;

/// Process-wide state shared by the gateway handlers and startup.
pub struct App {
    pub config: Arc<Config>,
    pub modules: Arc<Modules>,
}

impl App {
    pub fn new(config: Config, modules: Arc<Modules>) -> Self {
        Self {
            config: Arc::new(config),
            modules,
        }
    }
}
