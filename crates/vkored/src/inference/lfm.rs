//! The LFM3 model on Core ML, as the local API's backend.
//!
//! The model runs on a thread of its own ([`vkore_lfm::engine`]); this turns
//! the API's requests into its conversations and its replies back. It decodes
//! greedily, so a request that asks for sampling is refused rather than
//! answered differently.

use std::{
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

use axum::http::StatusCode;
use serde_json::{Map, Value};
use tokio::sync::{mpsc, oneshot};
use vkore_lfm::{
    engine::{self, Busy, Engine},
    prompt::{self, Turn},
    session::{self, Failure, Finish},
};

use super::{ApiError, Backend, Call, ChatRequest, Completion, FinishReason, Message, Model, Tool};

pub use vkore_lfm::engine::{Compute, NAME, Stage};

/// A reply's length when the request does not say.
const DEFAULT_REPLY: usize = 1024;

pub struct Lfm {
    engine: Engine,
}

impl Lfm {
    /// Load the model at `path`. This takes tens of seconds; `progress` hears
    /// how far it is.
    pub fn start(
        path: PathBuf,
        compute: Compute,
        progress: impl FnMut(Stage) + Send + 'static,
    ) -> Result<Self, String> {
        Ok(Self {
            engine: Engine::start(path, compute, progress)?,
        })
    }
}

/// A value as the model's format writes it: text as it is, the rest as JSON
/// the way Python writes it, which is what the model was trained on.
fn render(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        Value::Null => "null".into(),
        Value::Bool(flag) => flag.to_string(),
        other => python_json(other),
    }
}

/// JSON with a space after each comma and colon, as Python's `json.dumps`.
fn python_json(value: &Value) -> String {
    match value {
        Value::Array(items) => {
            let items: Vec<String> = items.iter().map(python_json).collect();
            format!("[{}]", items.join(", "))
        }
        Value::Object(fields) => {
            let fields: Vec<String> = fields
                .iter()
                .map(|(name, value)| {
                    format!("{}: {}", Value::String(name.clone()), python_json(value))
                })
                .collect();
            format!("{{{}}}", fields.join(", "))
        }
        other => other.to_string(),
    }
}

/// A tool as the one line the model reads: name, description, parameters.
fn tool_line(tool: &Tool) -> String {
    let mut fields = vec![format!(
        "\"name\": {}",
        Value::String(tool.function.name.clone())
    )];
    if let Some(description) = &tool.function.description {
        fields.push(format!(
            "\"description\": {}",
            Value::String(description.clone())
        ));
    }
    if let Some(parameters) = &tool.function.parameters {
        fields.push(format!("\"parameters\": {}", python_json(parameters)));
    }
    format!("{{{}}}", fields.join(", "))
}

fn turn(message: &Message) -> Turn {
    match message.role.as_str() {
        "assistant" => Turn::Assistant {
            text: message.content.clone(),
            calls: message
                .tool_calls
                .iter()
                .map(|call| {
                    // Validated as an object before it reaches a backend.
                    let arguments =
                        serde_json::from_str::<Map<String, Value>>(&call.function.arguments)
                            .unwrap_or_default();
                    prompt::Call {
                        name: call.function.name.clone(),
                        arguments: arguments
                            .iter()
                            .map(|(name, value)| (name.clone(), render(value)))
                            .collect(),
                    }
                })
                .collect(),
        },
        "tool" => Turn::Tool(message.content.clone()),
        "user" => Turn::User(message.content.clone()),
        _ => Turn::System(message.content.clone()),
    }
}

/// What a parameter's schema says its type is.
fn declared<'a>(tool: Option<&'a Tool>, name: &str) -> Option<&'a str> {
    tool?
        .function
        .parameters
        .as_ref()?
        .get("properties")?
        .get(name)?
        .get("type")?
        .as_str()
}

/// The arguments of a call, as JSON text. The model writes every value as text;
/// a parameter that is declared a number, a flag or a structure is read as one,
/// and a value that is not one is an error rather than a guess. A call to a
/// function that was not offered has no declarations, so its values stay text.
fn arguments(tool: Option<&Tool>, call: &prompt::Call) -> Result<String, ApiError> {
    let mut object = Map::new();
    for (name, text) in &call.arguments {
        let value = match declared(tool, name) {
            Some("integer" | "number" | "boolean" | "null" | "object" | "array") => {
                serde_json::from_str(text.trim()).map_err(|_| {
                    wrong(format!(
                        "the model wrote {text:?} for {name} of {}, which is not the JSON it needs",
                        call.name
                    ))
                })?
            }
            _ => Value::String(text.clone()),
        };
        object.insert(name.clone(), value);
    }
    Ok(Value::Object(object).to_string())
}

fn wrong(message: String) -> ApiError {
    ApiError::new(StatusCode::BAD_GATEWAY, "invalid_backend_response", message)
}

fn failed(failure: Failure) -> ApiError {
    match failure {
        Failure::Cancelled => ApiError::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "cancelled",
            "The request was cancelled",
        ),
        Failure::TooLong { prompt, context } => ApiError::new(
            StatusCode::BAD_REQUEST,
            "context_length_exceeded",
            format!(
                "The conversation takes {prompt} of the model's {context} tokens, leaving too little to answer"
            ),
        ),
        Failure::Other(message) => {
            ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, "backend_error", message)
        }
    }
}

/// Sets the flag when dropped: a request whose caller has gone away.
struct Cancel(Arc<AtomicBool>);

impl Drop for Cancel {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Relaxed);
    }
}

impl Backend for Lfm {
    async fn models(&self) -> Result<Vec<Model>, ApiError> {
        Ok(vec![Model {
            id: engine::NAME.into(),
        }])
    }

    async fn complete(
        &self,
        request: ChatRequest,
        deltas: Option<mpsc::UnboundedSender<String>>,
    ) -> Result<Completion, ApiError> {
        if request.temperature.is_some_and(|t| t != 0.0) || request.top_p.is_some_and(|p| p < 1.0) {
            return Err(ApiError::invalid(
                "This model decodes greedily: leave temperature out or make it 0, and top_p 1",
            ));
        }
        let limit = request
            .max_tokens
            .or(request.max_completion_tokens)
            .map_or(DEFAULT_REPLY, |n| n as usize);
        let work = session::Request {
            turns: request.messages.iter().map(turn).collect(),
            tools: request
                .tools
                .iter()
                .map(|t| prompt::Tool(tool_line(t)))
                .collect(),
            limit,
        };
        let cancel = Arc::new(AtomicBool::new(false));
        let _cancel = Cancel(cancel.clone());
        let (finished, result) = oneshot::channel();
        self.engine
            .submit(
                work,
                cancel,
                move |words| {
                    if let Some(deltas) = &deltas {
                        let _ = deltas.send(words.to_owned());
                    }
                },
                move |outcome| {
                    let _ = finished.send(outcome);
                },
            )
            .map_err(|Busy| {
                ApiError::new(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "model_busy",
                    "The model is answering another request; try again shortly",
                )
            })?;
        let generated = result
            .await
            .map_err(|_| {
                ApiError::new(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "backend_error",
                    "The model stopped before answering",
                )
            })?
            .map_err(failed)?;

        let mut calls = Vec::new();
        for call in &generated.calls {
            // A name that was not offered goes on to the client, as other servers
            // do: it can tell the model there is no such function, and go on.
            let tool = request.tools.iter().find(|t| t.function.name == call.name);
            calls.push(Call {
                name: call.name.clone(),
                arguments: arguments(tool, call)?,
            });
        }
        Ok(Completion {
            text: generated.text,
            calls,
            finish_reason: match generated.finish {
                Finish::Stop => FinishReason::Stop,
                Finish::Length => FinishReason::Length,
                Finish::Calls => FinishReason::ToolCalls,
            },
            prompt_tokens: u32::try_from(generated.prompt_tokens).unwrap_or(u32::MAX),
            completion_tokens: u32::try_from(generated.completion_tokens).unwrap_or(u32::MAX),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn tool() -> Tool {
        serde_json::from_value(
            json!({"type": "function", "function": {"name": "type_console",
            "description": "Type a line", "parameters": {"type": "object",
            "properties": {"text": {"type": "string"}, "count": {"type": "integer"}}}}}),
        )
        .unwrap()
    }

    #[test]
    fn a_tool_is_one_line_in_the_models_own_spacing() {
        assert_eq!(
            tool_line(&tool()),
            r#"{"name": "type_console", "description": "Type a line", "parameters": {"properties": {"count": {"type": "integer"}, "text": {"type": "string"}}, "type": "object"}}"#
        );
    }

    #[test]
    fn values_are_written_as_the_model_reads_them() {
        assert_eq!(render(&json!("ls -l")), "ls -l");
        assert_eq!(render(&json!(true)), "true");
        assert_eq!(render(&json!(null)), "null");
        assert_eq!(render(&json!(3)), "3");
        assert_eq!(render(&json!({"a": [1, 2]})), r#"{"a": [1, 2]}"#);
    }

    #[test]
    fn arguments_take_their_declared_types_and_refuse_a_wrong_one() {
        let call = |count: &str| prompt::Call {
            name: "type_console".into(),
            arguments: vec![("text".into(), "12".into()), ("count".into(), count.into())],
        };
        let json = arguments(Some(&tool()), &call("3")).unwrap();
        assert_eq!(
            serde_json::from_str::<Value>(&json).unwrap(),
            json!({"text": "12", "count": 3})
        );
        assert!(arguments(Some(&tool()), &call("three")).is_err());
        // Not offered: nothing declares a type, so nothing is refused.
        assert_eq!(
            arguments(None, &call("three")).unwrap(),
            r#"{"count":"three","text":"12"}"#
        );
    }
}
