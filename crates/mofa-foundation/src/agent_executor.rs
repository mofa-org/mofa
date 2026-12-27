use crate::llm::client::LLMClient;
use crate::llm::types::{LLMError, ResponseFormat};
use crate::schema_validator::{SchemaError, SchemaValidator};
use mofa_kernel::structured_output::StructuredOutput;
use serde_json::Value;

/// Error types for `AgentExecutor`.
#[derive(Debug, thiserror::Error)]
pub enum ExecutorError {
    #[error("schema error: {0}")]
    Schema(#[from] SchemaError),
    #[error("LLM error: {0}")]
    Llm(#[from] LLMError),
    #[error("validation failed after {retries} retries: {message}")]
    ValidationFailed { retries: usize, message: String },
    #[error("deserialization error: {0}")]
    Deserialize(#[from] serde_json::Error),
}

/// Executes LLM requests and validates the response against a JSON Schema,
/// retrying with a correction prompt on validation failure.
pub struct AgentExecutor {
    client: LLMClient,
    schema_validator: SchemaValidator,
    response_format: ResponseFormat,
}

impl AgentExecutor {
    /// Creates a new `AgentExecutor` with the given LLM client and JSON Schema string.
    pub fn new(client: LLMClient, schema_str: &str) -> Result<Self, ExecutorError> {
        let schema_validator = SchemaValidator::new(schema_str)?;
        let response_format = ResponseFormat::json_schema(schema_validator.schema().clone());
        Ok(AgentExecutor {
            client,
            schema_validator,
            response_format,
        })
    }

    /// Creates a new `AgentExecutor` from a parsed JSON Schema value.
    pub fn new_with_schema_value(client: LLMClient, schema: Value) -> Result<Self, ExecutorError> {
        let schema_validator = SchemaValidator::from_value(&schema)?;
        Ok(AgentExecutor {
            client,
            schema_validator,
            response_format: ResponseFormat::json_schema(schema),
        })
    }

    /// Creates a new `AgentExecutor` from a structured-output response format.
    ///
    /// The response format must be `json_schema` and carries the schema used
    /// both for the provider request and for response validation.
    pub fn new_from_response_format(
        client: LLMClient,
        response_format: ResponseFormat,
    ) -> Result<Self, ExecutorError> {
        let schema_validator = SchemaValidator::from_response_format(&response_format)?;
        Ok(AgentExecutor {
            client,
            schema_validator,
            response_format,
        })
    }

    /// Access the schema validator used for response validation.
    pub fn schema_validator(&self) -> &SchemaValidator {
        &self.schema_validator
    }

    /// Access the response format sent to the LLM provider.
    pub fn response_format(&self) -> &ResponseFormat {
        &self.response_format
    }

    /// Sends `prompt` to the LLM and deserializes the response into `T`.
    ///
    /// If the response fails schema validation the executor sends a correction
    /// prompt and retries up to `max_retries` times before returning
    /// `ExecutorError::ValidationFailed`.
    pub async fn execute<T>(&self, prompt: &str, max_retries: usize) -> Result<T, ExecutorError>
    where
        T: for<'de> serde::Deserialize<'de> + StructuredOutput,
    {
        let schema_hint = format!(
            "\n\nRespond with valid JSON that matches this schema exactly:\n{}",
            T::schema()
        );
        let base_prompt = format!("{prompt}{schema_hint}");

        let mut attempt = 0;
        let mut last_error = String::new();

        loop {
            let current_prompt = if attempt == 0 {
                base_prompt.clone()
            } else {
                format!(
                    "{base_prompt}\n\nYour previous response was invalid: {last_error}\nPlease fix it and respond with valid JSON only."
                )
            };

            let raw = self
                .client
                .chat()
                .response_format(self.response_format.clone())
                .user(&current_prompt)
                .send()
                .await?
                .content()
                .ok_or_else(|| LLMError::Other("No content in response".to_string()))?
                .to_string();

            match self.schema_validator.validate(&raw) {
                Ok(value) => {
                    return serde_json::from_value(value).map_err(ExecutorError::Deserialize);
                }
                Err(e) => {
                    if attempt >= max_retries {
                        return Err(ExecutorError::ValidationFailed {
                            retries: attempt,
                            message: e,
                        });
                    }
                    last_error = e;
                    attempt += 1;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::llm::provider::{ChatStream, LLMProvider};
    use crate::llm::types::{
        ChatCompletionRequest, ChatCompletionResponse, ChatMessage, Choice, FinishReason,
        LLMResult, ResponseFormat,
    };
    use std::sync::{Arc, Mutex};

    struct MockProvider {
        replies: Mutex<std::collections::VecDeque<String>>,
        requests: Mutex<Vec<ChatCompletionRequest>>,
    }

    impl MockProvider {
        fn new(replies: Vec<&str>) -> Self {
            Self {
                replies: Mutex::new(replies.into_iter().map(ToOwned::to_owned).collect()),
                requests: Mutex::new(Vec::new()),
            }
        }

        fn requests(&self) -> Vec<ChatCompletionRequest> {
            self.requests.lock().unwrap().clone()
        }
    }

    #[async_trait::async_trait]
    impl LLMProvider for MockProvider {
        fn name(&self) -> &str {
            "mock"
        }

        fn default_model(&self) -> &str {
            "mock-model"
        }

        async fn chat(&self, request: ChatCompletionRequest) -> LLMResult<ChatCompletionResponse> {
            self.requests.lock().unwrap().push(request);
            let content = self
                .replies
                .lock()
                .unwrap()
                .pop_front()
                .unwrap_or_else(|| "{}".to_string());
            Ok(ChatCompletionResponse {
                id: "test".to_string(),
                object: "chat.completion".to_string(),
                created: 0,
                model: "mock-model".to_string(),
                choices: vec![Choice {
                    index: 0,
                    message: ChatMessage::assistant(content),
                    finish_reason: Some(FinishReason::Stop),
                    logprobs: None,
                }],
                usage: None,
                system_fingerprint: None,
            })
        }

        async fn chat_stream(&self, _request: ChatCompletionRequest) -> LLMResult<ChatStream> {
            Err(LLMError::ProviderNotSupported("stream".to_string()))
        }
    }

    #[derive(Debug, PartialEq, serde::Deserialize)]
    struct Answer {
        value: i32,
    }

    impl StructuredOutput for Answer {
        fn schema() -> &'static str {
            r#"{"type":"object","properties":{"value":{"type":"integer"}},"required":["value"],"additionalProperties":false}"#
        }
    }

    fn schema_value() -> Value {
        serde_json::from_str(Answer::schema()).unwrap()
    }

    #[tokio::test]
    async fn sends_json_schema_and_retries_on_validation_failure() {
        let provider = Arc::new(MockProvider::new(vec![
            r#"{"value":"not-an-integer"}"#,
            r#"{"value":42}"#,
        ]));
        let client = LLMClient::new(provider.clone());
        let executor = AgentExecutor::new_with_schema_value(client, schema_value()).unwrap();
        assert_eq!(executor.response_format().format_type, "json_schema");

        let answer: Answer = executor.execute("compute", 1).await.unwrap();
        assert_eq!(answer, Answer { value: 42 });

        let requests = provider.requests();
        assert_eq!(requests.len(), 2);
        for request in &requests {
            let format = request.response_format.as_ref().expect("response format");
            assert_eq!(format.format_type, "json_schema");
            assert_eq!(format.json_schema, Some(schema_value()));
        }
        let retry_prompt = requests[1]
            .messages
            .iter()
            .filter_map(|m| m.text_content())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(retry_prompt.contains("previous response was invalid"));
    }

    #[tokio::test]
    async fn new_from_response_format_validates_and_errors_on_non_schema() {
        let provider = Arc::new(MockProvider::new(vec![r#"{"value":1}"#]));
        let client = LLMClient::new(provider.clone());

        let err = AgentExecutor::new_from_response_format(client, ResponseFormat::json())
            .err()
            .unwrap();
        assert!(matches!(err, ExecutorError::Schema(_)));

        let format = ResponseFormat::json_schema(schema_value());
        let executor =
            AgentExecutor::new_from_response_format(LLMClient::new(provider), format.clone())
                .unwrap();
        assert_eq!(executor.response_format().format_type, "json_schema");
        let answer: Answer = executor.execute("compute", 0).await.unwrap();
        assert_eq!(answer.value, 1);
    }
}
