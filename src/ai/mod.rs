//! Text to diagram: turns a plain-text description into Mermaid code with
//! an AI model, using an API key the user brings (Anthropic only for now;
//! see `provider`). SketchFlow never pays
//! for these calls. A key either stays in the user's browser (sent with each
//! request and never stored here) or is saved, encrypted, for everyone in a
//! workspace.

pub mod diagram;
pub mod keys;
pub mod provider;
