//! Eval runner for the agentex harness (issue #225): runs a fixed task set
//! on a provider, records each run in SQLite and compares two labels. Also
//! records how agent commits were verified, and runs cross-session groups
//! of tickets. See `docs/evals.md`.

pub mod db;
pub mod group;
pub mod run;
pub mod stats;
pub mod tasks;
pub mod verify;
