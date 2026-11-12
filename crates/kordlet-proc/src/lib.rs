//! Bounded subprocess runner, process trees, state lock, atomic writes, clocks, peer credentials, filesystem kind, environment construction and OS sandbox profiles.
//!
//! Part of the Kordlet v2 workspace. Modules marked "Not built yet" are stubs that the work package owning them fills.

pub mod clock;
pub mod env;
pub mod fs;
pub mod lock;
pub mod peer;
pub mod posix;
pub mod power;
pub mod run;
pub mod sandbox;
pub mod sleep;
pub mod sysfacts;
pub mod tree;
pub mod windows;

pub use clock::{awake_us, continuous_us};
pub use env::EnvSpec;
pub use fs::{CopyKind, FsKind, atomic_write, clone_or_copy, fs_kind, private_dir};
pub use lock::{LockBusy, StateLock};
pub use peer::{PeerCred, PeerSource, peer_of};
pub use run::{BoundedCommand, CancelToken, OutputSink, RunError, RunResult, StdinSpec, StreamCaps, WindowMode, run};
pub use tree::spawn_detached;
