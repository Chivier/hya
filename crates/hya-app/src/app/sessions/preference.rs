use crate::app::control::lock_unpoison;
use std::sync::{Arc, Mutex};

/// The host may change this between creation of two sessions.
#[derive(Default, Clone)]
pub struct DefaultAgent(Arc<Mutex<Option<String>>>);
impl DefaultAgent {
    pub fn new(agent: Option<String>) -> Self {
        Self(Arc::new(Mutex::new(agent)))
    }
    pub fn current(&self) -> Option<String> {
        lock_unpoison(&self.0).clone()
    }
    pub fn set(&self, agent: Option<String>) {
        *lock_unpoison(&self.0) = agent;
    }
}
