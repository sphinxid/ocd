//! Non-chat modalities (spec §8). Image generation ([`crate::image`]) and decisions ([`crate::decision`]) are ported
//! for their inline `generate` call, the one core makes; video ([`crate::video`], 2.4.1) for the queued `start`,
//! `status`, `result` and `cancel` calls core's video jobs make, with every video protocol a bundled package uses
//! (`xai-video`, `minimax-video`, `openrouter-video`, `seedance-video`,
//! `google-interactions-video`); speech ([`crate::speech`], 2.6.4) for its `stream` and `generate` calls with every
//! speech protocol (`openai-speech`, `google-speech`, `xai-speech`, `elevenlabs-speech`, `deepgram-speech`,
//! `cartesia-speech`); transcription ([`crate::transcription`], 2.6.4) for its `generate` and `stream` calls (and a
//! queued route's `start`, `status`, `result` and `cancel`) with every
//! transcription protocol (`openai-transcription`, `google-transcription`, `deepgram-transcription`,
//! `elevenlabs-transcription`, `assemblyai-transcription`).
//!
//! TODO: the image stream and queued image generations (`Image.stream`, `start`, `resume`), the `Generation` handle's
//! `await`/`events` polling for video, the polling `Generation` helper and the experimental evaluation clients. None
//! are used by core.
