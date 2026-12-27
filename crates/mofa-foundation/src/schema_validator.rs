use crate::llm::types::ResponseFormat;
use jsonschema::JSONSchema;
use serde_json::Value;

/// Error types for schema validation.
#[derive(Debug, thiserror::Error)]
pub enum SchemaError {
    #[error("invalid schema JSON: {0}")]
    InvalidJson(#[from] serde_json::Error),
    #[error("invalid JSON Schema: {0}")]
    InvalidSchema(String),
}

/// Validates JSON responses against a JSON Schema.
pub struct SchemaValidator {
    schema: Value,
    compiled: JSONSchema,
}

impl SchemaValidator {
    /// Creates a new `SchemaValidator` from a JSON Schema string.
    pub fn new(schema_str: &str) -> Result<Self, SchemaError> {
        let schema: Value = serde_json::from_str(schema_str)?;
        Self::from_value(&schema)
    }

    /// Creates a new `SchemaValidator` from a parsed JSON Schema value.
    pub fn from_value(schema: &Value) -> Result<Self, SchemaError> {
        let compiled =
            JSONSchema::compile(schema).map_err(|e| SchemaError::InvalidSchema(e.to_string()))?;
        Ok(SchemaValidator {
            schema: schema.clone(),
            compiled,
        })
    }

    /// Creates a validator from a structured-output response format.
    ///
    /// Returns an error unless the format is `json_schema` and carries a
    /// schema payload.
    pub fn from_response_format(format: &ResponseFormat) -> Result<Self, SchemaError> {
        if format.format_type != "json_schema" {
            return Err(SchemaError::InvalidSchema(format!(
                "response format '{}' does not carry a JSON Schema; expected 'json_schema'",
                format.format_type
            )));
        }
        let schema = format.json_schema.as_ref().ok_or_else(|| {
            SchemaError::InvalidSchema(
                "json_schema response format is missing the `json_schema` payload".to_string(),
            )
        })?;
        Self::from_value(schema)
    }

    /// Returns the parsed schema this validator was compiled from.
    pub fn schema(&self) -> &Value {
        &self.schema
    }

    /// Validates an already parsed JSON value against the schema.
    pub fn validate_value(&self, value: &Value) -> Result<(), String> {
        if let Err(errors) = self.compiled.validate(value) {
            let messages: Vec<String> = errors.map(|e| e.to_string()).collect();
            return Err(messages.join("; "));
        }
        Ok(())
    }

    /// Validates a raw JSON string against the schema.
    ///
    /// Returns the parsed `Value` on success, or a string describing all
    /// validation errors on failure.
    pub fn validate(&self, response: &str) -> Result<Value, String> {
        let value: Value = serde_json::from_str(response).map_err(|e| e.to_string())?;
        self.validate_value(&value)?;
        Ok(value)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn object_schema() -> Value {
        json!({
            "type": "object",
            "properties": {
                "name": { "type": "string" },
                "score": { "type": "integer", "minimum": 0, "maximum": 100 }
            },
            "required": ["name", "score"],
            "additionalProperties": false
        })
    }

    #[test]
    fn validates_parsed_value_and_reports_all_errors() {
        let validator = SchemaValidator::from_value(&object_schema()).unwrap();
        assert_eq!(validator.schema(), &object_schema());

        let valid = json!({"name": "alice", "score": 99});
        assert!(validator.validate_value(&valid).is_ok());
        assert_eq!(
            validator.validate(valid.to_string().as_str()).unwrap(),
            valid
        );

        let missing = json!({});
        let err = validator.validate_value(&missing).unwrap_err();
        assert!(err.contains("name"), "unexpected error: {err}");
        assert!(err.contains("score"), "unexpected error: {err}");

        let extra = json!({"name": "alice", "score": 101, "extra": true});
        let err = validator.validate_value(&extra).unwrap_err();
        assert!(!err.is_empty());
    }

    #[test]
    fn builds_validator_from_response_format() {
        let format = ResponseFormat::json_schema(object_schema());
        let validator = SchemaValidator::from_response_format(&format).unwrap();
        assert!(validator.validate(r#"{"name":"bob","score":10}"#).is_ok());
        assert!(validator.validate(r#"{"name":"bob"}"#).is_err());

        assert!(matches!(
            SchemaValidator::from_response_format(&ResponseFormat::json()),
            Err(SchemaError::InvalidSchema(_))
        ));
        let empty = ResponseFormat {
            format_type: "json_schema".to_string(),
            json_schema: None,
        };
        assert!(matches!(
            SchemaValidator::from_response_format(&empty),
            Err(SchemaError::InvalidSchema(_))
        ));
        let invalid_schema = ResponseFormat::json_schema(json!({"type": "not-a-type"}));
        assert!(SchemaValidator::from_response_format(&invalid_schema).is_err());
    }

    #[test]
    fn rejects_malformed_json_and_schema() {
        let validator = SchemaValidator::from_value(&object_schema()).unwrap();
        assert!(validator.validate("not json").is_err());
        assert!(SchemaValidator::new("{not json}").is_err());
        assert!(SchemaValidator::from_value(&json!({"type": 42})).is_err());
    }
}
