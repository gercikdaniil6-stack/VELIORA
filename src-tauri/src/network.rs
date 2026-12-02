//! Owns the network operations and resources that must be stopped together.
use crate::{component::Component, proxy, tgws, zapret};
use parking_lot::Mutex;
use std::sync::{atomic::AtomicBool, Arc};

pub struct Network {
    pub operation: Mutex<()>,
    pub checks: tokio::sync::Mutex<()>,
    pub proxy: Mutex<Option<proxy::Lease>>,
    pub tgws: Arc<Component>,
    pub zapret: Arc<Component>,
    pub quitting: AtomicBool,
}

impl Default for Network {
    fn default() -> Self {
        Self {
            operation: Mutex::new(()),
            checks: Default::default(),
            proxy: Mutex::new(None),
            tgws: Arc::new(Component::new("tgws")),
            zapret: Arc::new(Component::new("zapret")),
            quitting: AtomicBool::new(false),
        }
    }
}

impl Network {
    pub fn stop_owned(&self) -> Result<(), String> {
        tgws::stop(&self.tgws);
        zapret::stop(&self.zapret);
        if !self.tgws.drained() || !self.zapret.drained() {
            return Err("Не подтверждена остановка собственного сетевого процесса VELIORA.".into());
        }
        Ok(())
    }
}
