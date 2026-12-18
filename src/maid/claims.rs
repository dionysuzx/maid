//! An exclusive claim spans verification, execution, posting and recording.
//! Worker capacity is separate so a thread scan never consumes execution slots.
use std::{
    collections::HashSet,
    sync::{Arc, Mutex},
};

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub(super) enum WorkKey {
    Comment(String),
    PullRequest(String),
}

#[derive(Clone, Default)]
pub(super) struct Claims(Arc<Mutex<HashSet<WorkKey>>>);

pub(super) struct Claim {
    key: WorkKey,
    claims: Claims,
}

impl Claims {
    pub fn acquire(&self, key: WorkKey) -> Option<Claim> {
        if !self
            .0
            .lock()
            .expect("claims lock poisoned")
            .insert(key.clone())
        {
            return None;
        }
        Some(Claim {
            key,
            claims: self.clone(),
        })
    }
}

impl Drop for Claim {
    fn drop(&mut self) {
        self.claims
            .0
            .lock()
            .expect("claims lock poisoned")
            .remove(&self.key);
    }
}
