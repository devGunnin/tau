//! Tau runs the Claude Code, Codex and agy CLIs headless and stays out of the agent's way.
//!
//! ```no_run
//! use tau::{Engine, Event, RunSpec};
//!
//! let run = tau::start(RunSpec::new(Engine::ClaudeCode, "List the files here."))?;
//! let cancel = run.canceller(); // hand to another thread to stop the run
//! for event in run {
//!     if let Event::Done(done) = event {
//!         println!("{:?}: {}", done.status, done.final_text);
//!     }
//! }
//! # drop(cancel);
//! # Ok::<(), tau::Error>(())
//! ```

mod agy;
mod claude;
mod codex;
mod event;
mod login;
mod process;
mod run;
mod spec;
mod subscription;

pub use event::{Done, Event, Status, Tokens};
pub use run::{Canceller, Run, run, start, start_reaping};
pub use spec::{Engine, Error, Lineage, PREAMBLE, RunSpec};
