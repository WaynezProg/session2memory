use serde_json::Value;

use crate::llm_extract::{
    parse_llm_extract_payload, LlmExtractBackend, LlmExtractError, LlmExtractItem,
};
use crate::models::SessionMessage;

#[derive(Debug, Clone)]
pub struct MockLlmExtractBackend {
    items_payload: Vec<Value>,
}

impl MockLlmExtractBackend {
    pub fn new(items_payload: Vec<Value>) -> Self {
        Self { items_payload }
    }
}

impl LlmExtractBackend for MockLlmExtractBackend {
    fn extract(
        &self,
        _messages: &[SessionMessage],
        _workspace_id: &str,
    ) -> Result<Vec<LlmExtractItem>, LlmExtractError> {
        let encoded = serde_json::to_string(&self.items_payload)
            .map_err(|err| LlmExtractError::new(err.to_string()))?;
        parse_llm_extract_payload(&encoded).map_err(|err| LlmExtractError::new(err.to_string()))
    }
}
