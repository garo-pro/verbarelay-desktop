//! The parts of VerbaRelay Desktop that work without a window: the server client, the
//! history, the folder watcher, the job queue and the AI features. The tests cover this
//! crate; the window in `crates/app` only shows what happens here.

pub mod ai;
pub mod config;
pub mod engine;
pub mod export;
pub mod http;
pub mod secrets;
pub mod server;
pub mod sse;
pub mod store;
pub mod text;
pub mod update;
pub mod watch;

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

/// A flag that asks running work to stop. Clones share the flag.
#[derive(Clone, Default, Debug)]
pub struct Cancel(Arc<AtomicBool>);

impl Cancel {
    pub fn cancel(&self) {
        self.0.store(true, Ordering::Relaxed);
    }
    pub fn is_cancelled(&self) -> bool {
        self.0.load(Ordering::Relaxed)
    }
}
