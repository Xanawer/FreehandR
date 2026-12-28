//! Freehand: an agent harness with one ReAct loop and one bash tool. A Rust port of the Python Freehand.
#![recursion_limit = "256"]

mod acp;
mod background;
pub mod chat;
pub mod cli;
mod control;
pub mod conversation;
pub mod export;
#[cfg(feature = "gui")]
pub mod gui;
mod herdr;
pub mod hooks;
pub mod inputs;
mod json_process;
pub mod markdown;
pub mod mcp;
pub mod meter;
pub mod modelicons;
pub mod modelmetadata;
pub mod models;
mod platform;
mod process;
pub mod projects;
pub mod pyjson;
pub mod questions;
pub mod render;
pub mod repl;
pub mod rich;
pub mod runtime;
pub mod services;
pub mod session;
pub mod snapshots;
mod theme;
pub mod tui;
pub mod usercommands;
pub mod util;
mod web;

#[cfg(test)]
#[path = "../tests/common/mod.rs"]
mod common;
