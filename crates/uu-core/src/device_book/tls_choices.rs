//! Verification opt-outs belong to a running process and a single local
//! connection store. Neither account credentials nor saved books own them.
use anyhow::Result;
use std::{
    collections::HashMap,
    path::Path,
    sync::{Arc, Mutex, OnceLock},
};
use tokio::sync::watch;

#[derive(Default)]
pub(super) struct Choices {
    entries: Mutex<HashMap<String, watch::Sender<bool>>>,
}

pub(super) fn for_store(directory: &Path) -> Result<Arc<Choices>> {
    static RUN: OnceLock<Mutex<HashMap<String, Arc<Choices>>>> = OnceLock::new();
    let identity = crate::service_profile::directory_key(directory)?;
    Ok(RUN
        .get_or_init(Default::default)
        .lock()
        .unwrap()
        .entry(identity)
        .or_default()
        .clone())
}

impl Choices {
    pub(super) fn skip(&self, address: &str) -> bool {
        self.entries
            .lock()
            .unwrap()
            .get(address)
            .is_some_and(|choice| *choice.borrow())
    }

    pub(super) fn set(&self, address: &str, skip: bool) -> bool {
        let mut entries = self.entries.lock().unwrap();
        if !skip && !entries.contains_key(address) {
            return false;
        }
        entries
            .entry(address.to_owned())
            .or_insert_with(|| watch::channel(false).0)
            .send_if_modified(|current| {
                if *current == skip {
                    return false;
                }
                *current = skip;
                true
            })
    }

    pub(super) fn subscribe(&self, address: &str) -> watch::Receiver<bool> {
        self.entries
            .lock()
            .unwrap()
            .entry(address.to_owned())
            .or_insert_with(|| watch::channel(false).0)
            .subscribe()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn choices_default_to_verified_and_only_notify_the_selected_address() {
        let choices = Choices::default();
        let mut a = choices.subscribe("a");
        let b = choices.subscribe("b");
        assert!(!*a.borrow() && !*b.borrow());
        assert!(choices.set("a", true));
        assert!(a.has_changed().unwrap());
        assert!(*a.borrow_and_update() && !b.has_changed().unwrap());
        assert!(!choices.set("a", true));
        assert!(!a.has_changed().unwrap());
        assert!(choices.set("a", false));
        assert!(!*a.borrow_and_update());
        assert!(!Choices::default().skip("a"));
    }
}
