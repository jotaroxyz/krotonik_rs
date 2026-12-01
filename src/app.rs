use std::sync::{Arc, Mutex};

use crate::commands::Commands;
use crate::commands::dispatch::Cooldowns;
use crate::config::Config;
use crate::modules::Modules;

/// Process-wide state shared by the gateway handlers, commands and startup.
pub struct App {
    pub config: Arc<Config>,
    pub modules: Arc<Modules>,
    pub commands: Commands,
    pub cooldowns: Mutex<Cooldowns>,
}

impl App {
    pub fn new(config: Config, modules: Arc<Modules>, commands: Commands) -> Self {
        Self {
            config: Arc::new(config),
            modules,
            commands,
            cooldowns: Mutex::new(Cooldowns::default()),
        }
    }
}
