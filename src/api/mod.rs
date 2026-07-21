//! The Anthropic Messages API: wire types, error taxonomy, and the HTTP client.
//!
//! The crate's **only** door to the network: the loop, tools, and UI all reach the model
//! through the [`client::ModelClient`] trait, never `reqwest` directly, so a streaming or
//! replay backend can slot in behind the same seam.
//!
//! - [`types`]: faithful, non-streaming serde models of the wire format. Pure data.
//! - [`error`]: [`error::ApiError`], one `thiserror` enum for every failure at this
//!   boundary, each with an [`error::ApiError::help`] hint and a retryability verdict.
//! - [`client`]: the [`client::ModelClient`] trait and its `reqwest`-backed
//!   [`client::AnthropicClient`] (auth headers, timeout, retries).
//!
//! Because history replay re-sends stored conversations verbatim, [`types`] is deliberately
//! tolerant and lossless (unknown shapes and fields survive a round trip); see it for how.

pub mod client;
pub mod error;
pub mod types;
