//! Reformed Agent Desktop: the desktop window for Reformed Agent. This crate
//! links no engine crate; later steps talk to the agent over its local gateway.

pub mod app;
pub mod bridge;
pub mod chat;
pub mod client;
pub mod composer;
pub mod engine;
pub mod fonts;
pub mod instance;
pub mod onboarding;
pub mod palette;
pub mod proposal_review;
pub mod session_controls;
pub mod terminal_pane;
pub mod token;
pub mod ui;
