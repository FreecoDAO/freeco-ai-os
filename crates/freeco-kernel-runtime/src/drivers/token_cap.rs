//! Token cap for one delegated subtask.
//!
//! A limited copy forked with `agent_delegate` gets a token budget of its
//! own. Every model call the subtask makes goes through [`TokenCapDriver`],
//! which counts what each call used. Once the budget is spent the next call
//! is not sent: the driver answers it with a short note that ends the turn,
//! so the copy stops and hands back instead of running on.

use crate::llm_driver::{CompletionRequest, CompletionResponse, LlmDriver, LlmError, StreamEvent};
use async_trait::async_trait;
use freeco_types::message::{ContentBlock, StopReason, TokenUsage};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

/// The tokens one subtask may use, shared by every model call it makes.
#[derive(Debug)]
pub struct TokenBudget {
    cap: u64,
    used: AtomicU64,
}

impl TokenBudget {
    /// A budget of `cap` tokens, none used yet.
    pub fn new(cap: u64) -> Self {
        Self {
            cap,
            used: AtomicU64::new(0),
        }
    }

    /// The cap in tokens.
    pub fn cap(&self) -> u64 {
        self.cap
    }

    /// Tokens used so far.
    pub fn used(&self) -> u64 {
        self.used.load(Ordering::Relaxed)
    }

    /// Whether the budget is spent.
    pub fn exhausted(&self) -> bool {
        self.used() >= self.cap
    }

    /// Count what one model call used.
    pub fn record(&self, usage: &TokenUsage) {
        self.used.fetch_add(usage.total(), Ordering::Relaxed);
    }

    /// What the subtask is told instead of a model reply once the budget is
    /// spent. It ends the turn: no tool calls.
    fn stop_response(&self) -> CompletionResponse {
        CompletionResponse {
            content: vec![ContentBlock::Text {
                text: format!(
                    "[Stopped: this task reached its token cap of {} tokens ({} used). \
                     What was done so far is in this conversation.]",
                    self.cap,
                    self.used()
                ),
                provider_metadata: None,
            }],
            stop_reason: StopReason::EndTurn,
            tool_calls: Vec::new(),
            usage: TokenUsage::default(),
        }
    }
}

/// A driver that counts tokens against a [`TokenBudget`] and stops calling
/// the model once it is spent.
pub struct TokenCapDriver {
    inner: Arc<dyn LlmDriver>,
    budget: Arc<TokenBudget>,
}

impl TokenCapDriver {
    /// Wrap `inner` so its calls count against `budget`.
    pub fn new(inner: Arc<dyn LlmDriver>, budget: Arc<TokenBudget>) -> Self {
        Self { inner, budget }
    }
}

#[async_trait]
impl LlmDriver for TokenCapDriver {
    async fn complete(&self, request: CompletionRequest) -> Result<CompletionResponse, LlmError> {
        if self.budget.exhausted() {
            return Ok(self.budget.stop_response());
        }
        let response = self.inner.complete(request).await?;
        self.budget.record(&response.usage);
        Ok(response)
    }

    async fn stream(
        &self,
        request: CompletionRequest,
        tx: tokio::sync::mpsc::Sender<StreamEvent>,
    ) -> Result<CompletionResponse, LlmError> {
        if self.budget.exhausted() {
            let response = self.budget.stop_response();
            let _ = tx
                .send(StreamEvent::TextDelta {
                    text: response.text(),
                })
                .await;
            let _ = tx
                .send(StreamEvent::ContentComplete {
                    stop_reason: response.stop_reason,
                    usage: response.usage,
                })
                .await;
            return Ok(response);
        }
        let response = self.inner.stream(request, tx).await?;
        self.budget.record(&response.usage);
        Ok(response)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Fixed(u64);

    #[async_trait]
    impl LlmDriver for Fixed {
        async fn complete(&self, _r: CompletionRequest) -> Result<CompletionResponse, LlmError> {
            Ok(CompletionResponse {
                content: vec![ContentBlock::Text {
                    text: "working".into(),
                    provider_metadata: None,
                }],
                stop_reason: StopReason::ToolUse,
                tool_calls: Vec::new(),
                usage: TokenUsage {
                    input_tokens: self.0,
                    output_tokens: 0,
                },
            })
        }
    }

    fn request() -> CompletionRequest {
        CompletionRequest {
            model: "test".into(),
            messages: vec![],
            tools: vec![],
            max_tokens: 100,
            temperature: 0.0,
            system: None,
            thinking: None,
        }
    }

    #[tokio::test]
    async fn calls_stop_once_the_cap_is_spent() {
        let budget = Arc::new(TokenBudget::new(250));
        let driver = TokenCapDriver::new(Arc::new(Fixed(100)), budget.clone());
        for _ in 0..3 {
            let r = driver.complete(request()).await.unwrap();
            assert_eq!(r.stop_reason, StopReason::ToolUse);
        }
        assert_eq!(budget.used(), 300);
        assert!(budget.exhausted());
        let r = driver.complete(request()).await.unwrap();
        assert_eq!(r.stop_reason, StopReason::EndTurn);
        assert!(r.tool_calls.is_empty());
        assert!(r.text().contains("token cap of 250"));
        assert_eq!(budget.used(), 300, "a refused call costs nothing");
    }
}
