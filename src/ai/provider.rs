//! The AI providers a workspace or browser key can belong to. Text to
//! diagram is built to work with several; only Anthropic is supported for
//! now, and the others are refused with a plain message until they are.

use serde::{Deserialize, Serialize};

use crate::error::{AppError, AppResult};

/// The longest key accepted. Real keys are about 100–170 characters; this
/// only stops someone pasting something that clearly isn't one.
const MAX_KEY_LEN: usize = 300;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AiProvider {
    #[default]
    Anthropic,
    #[serde(rename = "openai")]
    OpenAi,
    Xai,
}

impl AiProvider {
    pub const ALL: [AiProvider; 3] = [AiProvider::Anthropic, AiProvider::OpenAi, AiProvider::Xai];

    /// As stored in `workspace_ai_keys.provider` and sent over the API.
    pub fn id(self) -> &'static str {
        match self {
            AiProvider::Anthropic => "anthropic",
            AiProvider::OpenAi => "openai",
            AiProvider::Xai => "xai",
        }
    }

    pub fn from_id(id: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|provider| provider.id() == id)
    }

    /// The company name people know.
    pub fn name(self) -> &'static str {
        match self {
            AiProvider::Anthropic => "Anthropic",
            AiProvider::OpenAi => "OpenAI",
            AiProvider::Xai => "xAI",
        }
    }

    /// How this provider's keys start, to catch a key pasted under the
    /// wrong provider.
    fn key_prefix(self) -> &'static str {
        match self {
            AiProvider::Anthropic => "sk-ant-",
            AiProvider::OpenAi => "sk-",
            AiProvider::Xai => "xai-",
        }
    }

    /// Whether Text to diagram can use this provider yet.
    pub fn is_supported(self) -> bool {
        matches!(self, AiProvider::Anthropic)
    }

    /// Refuses providers that aren't supported yet.
    pub fn require_supported(self) -> AppResult<Self> {
        if self.is_supported() {
            Ok(self)
        } else {
            Err(AppError::BadRequest(format!(
                "{} keys aren't supported yet. Use an Anthropic key for now.",
                self.name()
            )))
        }
    }

    /// Checks the shape of a pasted key and trims it. The provider confirms
    /// it separately (`diagram::verify_key`).
    pub fn normalize_key(self, value: &str) -> AppResult<String> {
        let key = value.trim();
        if key.is_empty() {
            return Err(AppError::BadRequest(format!(
                "Paste your {} API key.",
                self.name()
            )));
        }
        let wrong_shape = key.len() > MAX_KEY_LEN
            || key.chars().any(char::is_whitespace)
            || !key.starts_with(self.key_prefix())
            // An Anthropic key also starts with OpenAI's "sk-".
            || (self == AiProvider::OpenAi && key.starts_with("sk-ant-"));
        if wrong_shape {
            return Err(AppError::BadRequest(format!(
                "That doesn't look like an {} API key. It starts with {}.",
                self.name(),
                self.key_prefix()
            )));
        }
        Ok(key.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ids_round_trip_through_json_and_the_database_name() {
        for provider in AiProvider::ALL {
            let json = serde_json::to_string(&provider).unwrap();
            assert_eq!(json, format!("\"{}\"", provider.id()));
            assert_eq!(serde_json::from_str::<AiProvider>(&json).unwrap(), provider);
            assert_eq!(AiProvider::from_id(provider.id()), Some(provider));
        }
        assert_eq!(AiProvider::from_id("gemini"), None);
    }

    #[test]
    fn only_anthropic_is_supported_for_now() {
        assert!(AiProvider::Anthropic.require_supported().is_ok());
        let error = AiProvider::OpenAi.require_supported().unwrap_err();
        assert!(error
            .to_string()
            .contains("OpenAI keys aren't supported yet"));
        assert!(AiProvider::Xai.require_supported().is_err());
    }

    #[test]
    fn checks_each_providers_key_shape() {
        assert_eq!(
            AiProvider::Anthropic
                .normalize_key("  sk-ant-api03-abc  ")
                .unwrap(),
            "sk-ant-api03-abc"
        );
        assert!(AiProvider::Anthropic.normalize_key("sk-proj-abc").is_err());
        assert!(AiProvider::OpenAi.normalize_key("sk-proj-abc").is_ok());
        assert!(AiProvider::OpenAi
            .normalize_key("sk-ant-api03-abc")
            .is_err());
        assert!(AiProvider::Xai.normalize_key("xai-abc").is_ok());
        assert!(AiProvider::Xai.normalize_key("sk-abc").is_err());
        assert!(AiProvider::Anthropic.normalize_key("").is_err());
        assert!(AiProvider::Anthropic.normalize_key("sk-ant- abc").is_err());
    }
}
