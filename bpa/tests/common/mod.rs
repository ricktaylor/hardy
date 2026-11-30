//! Shared fixtures for the BPA integration tests.
//!
//! Each integration test binary compiles this module independently, so
//! items used by other test files appear unused in each binary.
#![allow(dead_code)]

use std::sync::{Arc, Mutex};

/// The component a factory built during registration.
///
/// A registration call answers with nothing, so the factory records what
/// it built here and the test drives the component through this slot.
pub struct Registered<T>(Mutex<Option<Arc<T>>>);

impl<T> Registered<T> {
    /// A slot for the component a registration is about to build.
    pub fn empty() -> Arc<Self> {
        Arc::new(Self(Mutex::new(None)))
    }

    /// Records the component the factory just built.
    pub fn set(&self, component: &Arc<T>) {
        *self.0.lock().expect("no test panics holding this") = Some(component.clone());
    }

    /// The component the registration built.
    pub fn get(&self) -> Arc<T> {
        self.0
            .lock()
            .expect("no test panics holding this")
            .clone()
            .expect("the registration built the component")
    }
}
