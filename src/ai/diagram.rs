//! Asks an AI model for Mermaid code that draws what the user described. The
//! UI turns the code into editable shapes with its existing Mermaid import.
//!
//! `generate` and `verify_key` pick the provider's implementation. Only
//! Anthropic (Claude) has one so far; adding OpenAI or xAI means a function
//! for each here, using the same `SYSTEM` prompt and `GeneratedDiagram`
//! shape, and marking it supported in `provider.rs`.

use std::time::Duration;

use anthropic::{
    types::beta::messages::{
        BetaEffortLevel, BetaFallbacksParam, BetaJsonOutputFormat, BetaMessageParam,
        BetaOutputConfig, BetaStopReason, MessageCreateParams,
    },
    types::models::ModelListParams,
    ApiErrorKind, CallError, Client,
};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use super::provider::AiProvider;
use crate::error::{AppError, AppResult};

const MODEL: &str = "claude-opus-5-5";
/// Lets a refused request be retried on another model instead of failing.
const FALLBACK_BETA: &str = "server-side-fallback-2026-07-01";
const MAX_OUTPUT_TOKENS: i64 = 16_000;
const TIMEOUT: Duration = Duration::from_secs(90);
/// The longest description accepted.
pub const MAX_PROMPT_CHARS: usize = 4_000;
/// The longest Mermaid code sent back when asking Claude to fix it.
const MAX_FIX_SOURCE_CHARS: usize = 20_000;

const SYSTEM: &str = "You turn a plain-language description into one Mermaid diagram for a whiteboard.

The diagram becomes editable shapes and arrows on the whiteboard, so use only these types: flowchart for processes, decisions, architectures and timelines of steps (the default), stateDiagram-v2 for states and transitions, classDiagram for classes, and erDiagram for data models. Never use sequenceDiagram, mindmap or other types: they can't become shapes. For interactions over time, draw a flowchart of the steps instead; for a mindmap, draw a flowchart that branches from the central idea.

Rules:
- Return valid Mermaid that renders with Mermaid 11 or later. No code fences, no comments, no %%{init}%% directives, no styling or classDef, no click or href lines, no HTML in labels.
- Use short, clear labels in the language of the description. Quote labels that contain punctuation.
- Keep it readable on a whiteboard: about 3 to 25 nodes. Group related nodes with subgraphs in flowcharts when it helps.
- If the description is vague, make sensible assumptions and draw a reasonable diagram rather than asking questions.
- The title is a few words naming the diagram.";

/// The reply Claude must give, enforced with structured outputs.
#[derive(Debug, Deserialize, Serialize, JsonSchema)]
pub struct GeneratedDiagram {
    /// A few words naming the diagram.
    pub title: String,
    /// The Mermaid source, with no code fence.
    pub mermaid: String,
}

/// What to ask for: a new diagram, a change to the current one, or a fix of
/// code that didn't render.
pub enum DiagramRequest<'a> {
    Describe(&'a str),
    /// The person's next message in the panel, applied to the diagram so far.
    Edit {
        instruction: &'a str,
        mermaid: &'a str,
    },
    Fix {
        description: &'a str,
        mermaid: &'a str,
        error: &'a str,
    },
}

pub fn check_prompt(prompt: &str) -> AppResult<&str> {
    let prompt = prompt.trim();
    if prompt.is_empty() {
        return Err(AppError::BadRequest(
            "Describe the diagram you want.".into(),
        ));
    }
    if prompt.chars().count() > MAX_PROMPT_CHARS {
        return Err(AppError::BadRequest(format!(
            "Keep the description under {MAX_PROMPT_CHARS} characters."
        )));
    }
    Ok(prompt)
}

fn user_message(request: &DiagramRequest<'_>) -> AppResult<String> {
    Ok(match request {
        DiagramRequest::Describe(description) => {
            format!("Draw this:\n\n{description}")
        }
        DiagramRequest::Edit {
            instruction,
            mermaid,
        } => {
            if mermaid.chars().count() > MAX_FIX_SOURCE_CHARS {
                return Err(AppError::BadRequest(
                    "This diagram is too long to change with AI. Start a new one.".into(),
                ));
            }
            format!(
                "This is the current diagram:\n\n{mermaid}\n\nChange it as follows, keeping everything else the same unless the change needs it:\n\n{instruction}\n\nReturn the complete updated diagram."
            )
        }
        DiagramRequest::Fix {
            description,
            mermaid,
            error,
        } => {
            if mermaid.chars().count() > MAX_FIX_SOURCE_CHARS {
                return Err(AppError::BadRequest(
                    "This diagram is too long to fix automatically.".into(),
                ));
            }
            let error: String = error.chars().take(2_000).collect();
            format!(
                "The request was:\n\n{description}\n\nThis Mermaid code failed to render:\n\n{mermaid}\n\nThe renderer reported:\n\n{error}\n\nReturn corrected Mermaid for the same diagram."
            )
        }
    })
}

/// Maps Anthropic errors to messages for the person whose key it is.
fn call_error(error: CallError) -> AppError {
    match error {
        CallError::Api(error) => match error.kind() {
            ApiErrorKind::Authentication => AppError::BadRequest(
                "Anthropic rejected this API key. Check it, or replace it.".into(),
            ),
            ApiErrorKind::PermissionDenied => AppError::BadRequest(
                "This API key isn't allowed to use Claude. Check its permissions in the Anthropic Console.".into(),
            ),
            ApiErrorKind::PaymentRequired => AppError::BadRequest(
                "The Anthropic account for this key is out of credit. Add credit in the Anthropic Console.".into(),
            ),
            ApiErrorKind::RateLimit => AppError::TooManyRequests(
                "This API key has reached its Anthropic rate limit. Try again in a minute.".into(),
            ),
            ApiErrorKind::Overloaded
            | ApiErrorKind::ServiceUnavailable
            | ApiErrorKind::InternalServerError
            | ApiErrorKind::GatewayTimeout => AppError::ServiceUnavailable(
                "Claude is busy right now. Try again in a minute.".into(),
            ),
            // Anthropic reports an empty balance as a 400, not a 402.
            ApiErrorKind::BadRequest
                if error
                    .message()
                    .is_some_and(|message| message.to_ascii_lowercase().contains("credit balance")) =>
            {
                AppError::BadRequest(
                    "The Anthropic account for this key is out of credit. Add credit in the Anthropic Console.".into(),
                )
            }
            _ => {
                // Anthropic's message names what it rejected; it never
                // contains the key.
                tracing::warn!(
                    subsystem = "ai",
                    event = "anthropic_request_failed",
                    status = ?error.kind(),
                    message = error.message().unwrap_or(""),
                    request_id = error.request_id().unwrap_or(""),
                    "Anthropic request failed"
                );
                AppError::ServiceUnavailable(
                    "Couldn't generate the diagram. Try again.".into(),
                )
            }
        },
        CallError::Timeout(_) => AppError::ServiceUnavailable(
            "Claude took too long to answer. Try a shorter description.".into(),
        ),
        other => {
            tracing::warn!(
                subsystem = "ai",
                event = "anthropic_request_failed",
                error = %other,
                "Anthropic request failed"
            );
            AppError::ServiceUnavailable("Couldn't reach Claude. Try again.".into())
        }
    }
}

/// Confirms the key works with the provider, without generating anything.
pub async fn verify_key(provider: AiProvider, api_key: &str) -> AppResult<()> {
    match provider.require_supported()? {
        AiProvider::Anthropic => verify_anthropic_key(api_key).await,
        AiProvider::OpenAi | AiProvider::Xai => unreachable!("refused by require_supported"),
    }
}

/// Generates the diagram with the provider the key belongs to.
pub async fn generate(
    provider: AiProvider,
    api_key: &str,
    request: DiagramRequest<'_>,
) -> AppResult<GeneratedDiagram> {
    match provider.require_supported()? {
        AiProvider::Anthropic => generate_with_claude(api_key, request).await,
        AiProvider::OpenAi | AiProvider::Xai => unreachable!("refused by require_supported"),
    }
}

fn client(api_key: &str) -> AppResult<Client> {
    Client::new(api_key)
        .map_err(|_| AppError::BadRequest("That doesn't look like an Anthropic API key.".into()))
}

/// A request that costs nothing: listing models.
async fn verify_anthropic_key(api_key: &str) -> AppResult<()> {
    let client = client(api_key)?;
    match tokio::time::timeout(
        Duration::from_secs(20),
        client.models().list(ModelListParams::new()),
    )
    .await
    {
        Ok(Ok(_)) => Ok(()),
        Ok(Err(error)) => Err(call_error(error)),
        Err(_) => Err(AppError::ServiceUnavailable(
            "Anthropic didn't answer in time. Try again.".into(),
        )),
    }
}

async fn generate_with_claude(
    api_key: &str,
    request: DiagramRequest<'_>,
) -> AppResult<GeneratedDiagram> {
    let client = client(api_key)?;
    let params = MessageCreateParams::new(
        MODEL,
        [BetaMessageParam::user(user_message(&request)?)],
        MAX_OUTPUT_TOKENS,
    )
    .system(SYSTEM)
    .output_config(
        BetaOutputConfig::new()
            .effort(BetaEffortLevel::Low)
            .format(BetaJsonOutputFormat::for_type::<GeneratedDiagram>()),
    )
    .add_beta(FALLBACK_BETA)
    .fallbacks(BetaFallbacksParam::Default);

    let message = match tokio::time::timeout(TIMEOUT, client.beta().messages().create(params)).await
    {
        Ok(Ok(message)) => message,
        Ok(Err(error)) => return Err(call_error(error)),
        Err(_) => {
            return Err(AppError::ServiceUnavailable(
                "Claude took too long to answer. Try a shorter description.".into(),
            ))
        }
    };
    tracing::info!(
        subsystem = "ai",
        event = "diagram_generated",
        provider = "anthropic",
        input_tokens = message.usage.input_tokens,
        output_tokens = message.usage.output_tokens,
        "Text to diagram request finished"
    );
    match message.stop_reason {
        Some(BetaStopReason::Refusal) => {
            return Err(AppError::BadRequest(
                "Claude declined to draw this. Try describing it differently.".into(),
            ))
        }
        Some(BetaStopReason::MaxTokens) => {
            return Err(AppError::BadRequest(
                "That diagram is too big to generate in one go. Try a smaller part of it.".into(),
            ))
        }
        _ => {}
    }
    let mut diagram: GeneratedDiagram = message.parse_output().map_err(|error| {
        tracing::warn!(subsystem = "ai", event = "diagram_unparsable", error = %error, "Claude's reply wasn't a diagram");
        AppError::ServiceUnavailable("Claude's answer wasn't a diagram. Try again.".into())
    })?;
    diagram.mermaid = strip_fence(&diagram.mermaid);
    diagram.title = diagram.title.trim().chars().take(120).collect();
    if diagram.mermaid.is_empty() {
        return Err(AppError::ServiceUnavailable(
            "Claude's answer wasn't a diagram. Try again.".into(),
        ));
    }
    Ok(diagram)
}

/// Removes a ```mermaid fence in case one slipped through.
fn strip_fence(source: &str) -> String {
    let trimmed = source.trim();
    let Some(rest) = trimmed.strip_prefix("```") else {
        return trimmed.to_string();
    };
    let rest = rest.strip_prefix("mermaid").unwrap_or(rest);
    rest.trim_end_matches('`').trim().to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn refuses_providers_that_arent_supported_yet_without_calling_them() {
        let error = generate(
            AiProvider::OpenAi,
            "sk-proj-abc",
            DiagramRequest::Describe("a login flow"),
        )
        .await
        .unwrap_err();
        assert!(error
            .to_string()
            .contains("OpenAI keys aren't supported yet"));
        assert!(verify_key(AiProvider::Xai, "xai-abc").await.is_err());
    }

    #[test]
    fn checks_the_description() {
        assert!(check_prompt("   ").is_err());
        assert_eq!(check_prompt("  a login flow ").unwrap(), "a login flow");
        assert!(check_prompt(&"x".repeat(MAX_PROMPT_CHARS + 1)).is_err());
    }

    #[test]
    fn strips_code_fences() {
        assert_eq!(
            strip_fence("```mermaid\nflowchart LR\nA-->B\n```"),
            "flowchart LR\nA-->B"
        );
        assert_eq!(strip_fence("flowchart TD\nA-->B"), "flowchart TD\nA-->B");
    }

    #[test]
    fn an_edit_request_includes_the_current_diagram_and_the_change() {
        let text = user_message(&DiagramRequest::Edit {
            instruction: "add a cache between API and DB",
            mermaid: "flowchart LR\nAPI-->DB",
        })
        .unwrap();
        assert!(text.contains("API-->DB"));
        assert!(text.contains("add a cache between API and DB"));
        assert!(user_message(&DiagramRequest::Edit {
            instruction: "x",
            mermaid: &"A".repeat(MAX_FIX_SOURCE_CHARS + 1),
        })
        .is_err());
    }

    #[test]
    fn a_fix_request_includes_the_failed_code_and_error() {
        let text = user_message(&DiagramRequest::Fix {
            description: "login",
            mermaid: "flowchart LR\nA-->",
            error: "Parse error on line 2",
        })
        .unwrap();
        assert!(text.contains("A-->"));
        assert!(text.contains("Parse error on line 2"));
    }
}
