//! `oc-ai`: provider-neutral LLM client for the opencode Rust port (port of `packages/ai` plus the
//! provider/catalog/credential parts of `packages/core`). See `README.md`.

pub mod json;
pub mod js_date;
pub mod error;
pub mod media;
pub mod types;
pub mod compile;
pub mod response;
pub mod route;
pub mod protocols;
pub mod client;
pub mod aisdk;
pub mod image;
pub mod video;
pub mod interactions_job;
pub mod decision;
pub mod audio;
pub mod speech;
pub mod transcription;

pub use client::{Client, Compiled, LLMStream, StreamDriver, StreamOptions};
pub use error::{AIError, ErrorKind, HttpContext, ProviderConfigurationError, ProviderError};
pub use media::{MediaAsset, MediaSource};
pub use response::{LLMResponse, ResponseState};
pub use route::{Endpoint, LanguageModel, Route};
pub use types::*;
pub use tokio_util::sync::CancellationToken;
pub mod providers;
pub mod catalog;
#[doc(hidden)]
pub mod testing;
pub mod credentials;
pub mod retry;
pub mod modalities;
