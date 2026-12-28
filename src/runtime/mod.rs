//! The agent runtime: the loop, the model APIs, sign-in and the call trace.

pub mod agent;
pub mod auth;
pub mod calltrace;
pub(crate) mod cliproxy;
pub mod compaction;
pub mod copilot;
pub mod http;
pub mod imagefiles;
pub mod images;
pub(crate) mod persistent;
pub mod pricing;
pub mod progress;
pub mod providers;
mod rtk;
pub mod shellenv;
pub(crate) mod telemetry;
pub(crate) mod tuning;
mod wsclient;
