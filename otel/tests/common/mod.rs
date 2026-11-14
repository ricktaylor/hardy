//! Fixtures shared between the integration-test binaries.
#![allow(dead_code, reason = "each test binary uses a subset of the fixtures")]

use std::{
    env::{remove_var, set_var, var_os},
    ffi::{OsStr, OsString},
};

/// A guard that sets or removes an environment variable, and restores its
/// previous value when dropped, even if the test panics.
///
/// Every test in a binary that uses it is `#[serial]`.
pub struct EnvGuard {
    key: &'static str,
    previous: Option<OsString>,
}

impl EnvGuard {
    pub fn set(key: &'static str, value: impl AsRef<OsStr>) -> Self {
        let previous = var_os(key);
        // SAFETY: every test in a binary that uses `EnvGuard` is
        // `#[serial]`, so no other thread reads or writes the environment.
        unsafe { set_var(key, value) };
        Self { key, previous }
    }

    pub fn remove(key: &'static str) -> Self {
        let previous = var_os(key);
        // SAFETY: every test in a binary that uses `EnvGuard` is
        // `#[serial]`, so no other thread reads or writes the environment.
        unsafe { remove_var(key) };
        Self { key, previous }
    }
}

impl Drop for EnvGuard {
    fn drop(&mut self) {
        // SAFETY: every test in a binary that uses `EnvGuard` is
        // `#[serial]`, so no other thread reads or writes the environment.
        unsafe {
            match &self.previous {
                Some(value) => set_var(self.key, value),
                None => remove_var(self.key),
            }
        }
    }
}
