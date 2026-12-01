//! Shared RPC transport, lifecycle, reducer, transcript, tool cards, and domain state for Wisp frontends.

#![forbid(unsafe_code)]

pub mod composer_images;
pub mod directory_completion;
pub mod error;
pub mod framing;
pub mod history;
mod hydration_profile;
pub mod lifecycle;
pub mod process;
pub mod prompt_history;
pub mod reducer;
pub mod runtime;
pub mod script_card;
pub mod text_sanitize;
pub mod tool_cards;
pub mod tool_detail;
pub mod tool_presentation;
pub mod transcript;
pub mod transport;
pub mod web_search;

pub use error::ClientError;
