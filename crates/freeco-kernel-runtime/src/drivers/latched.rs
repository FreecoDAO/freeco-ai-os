//! A driver that obeys the emergency stop.
//!
//! Every call is checked against the latch before it is sent, and raced
//! against the latch's token while it runs. When the stop is engaged mid-call
//! the inner future is dropped: an HTTP request's connection is closed and a
//! CLI driver's child process is killed (`kill_on_drop`).

use crate::estop::EmergencyStop;
use crate::llm_driver::{CompletionRequest, CompletionResponse, LlmDriver, LlmError, StreamEvent};
use async_trait::async_trait;
use std::sync::Arc;

/// Wraps a driver so the emergency stop can refuse and cancel its calls.
pub struct LatchedDriver {
    inner: Arc<dyn LlmDriver>,
    latch: Arc<EmergencyStop>,
}

impl LatchedDriver {
    /// Wrap `inner` with `latch`.
    pub fn new(inner: Arc<dyn LlmDriver>, latch: Arc<EmergencyStop>) -> Self {
        Self { inner, latch }
    }

    /// `inner` wrapped in a [`LatchedDriver`], as a trait object.
    pub fn wrap(inner: Arc<dyn LlmDriver>, latch: Arc<EmergencyStop>) -> Arc<dyn LlmDriver> {
        Arc::new(Self::new(inner, latch))
    }
}

#[async_trait]
impl LlmDriver for LatchedDriver {
    async fn complete(&self, request: CompletionRequest) -> Result<CompletionResponse, LlmError> {
        if self.latch.is_engaged() {
            return Err(LlmError::Halted);
        }
        let token = self.latch.token();
        tokio::select! {
            biased;
            _ = token.cancelled() => Err(LlmError::Halted),
            r = self.inner.complete(request) => r,
        }
    }

    async fn stream(
        &self,
        request: CompletionRequest,
        tx: tokio::sync::mpsc::Sender<StreamEvent>,
    ) -> Result<CompletionResponse, LlmError> {
        if self.latch.is_engaged() {
            return Err(LlmError::Halted);
        }
        let token = self.latch.token();
        tokio::select! {
            biased;
            _ = token.cancelled() => Err(LlmError::Halted),
            r = self.inner.stream(request, tx) => r,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use freeco_types::message::{StopReason, TokenUsage};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::Duration;

    /// A model that takes 30 seconds to answer, and notes whether its call
    /// was dropped before it finished.
    struct SlowDriver {
        finished: Arc<AtomicBool>,
    }

    #[async_trait]
    impl LlmDriver for SlowDriver {
        async fn complete(&self, _r: CompletionRequest) -> Result<CompletionResponse, LlmError> {
            tokio::time::sleep(Duration::from_secs(30)).await;
            self.finished.store(true, Ordering::SeqCst);
            Ok(CompletionResponse {
                content: vec![],
                stop_reason: StopReason::EndTurn,
                tool_calls: vec![],
                usage: TokenUsage::default(),
            })
        }
    }

    fn request() -> CompletionRequest {
        CompletionRequest {
            model: "m".to_string(),
            messages: vec![],
            tools: vec![],
            max_tokens: 10,
            temperature: 0.0,
            system: None,
            thinking: None,
        }
    }

    fn slow() -> (Arc<dyn LlmDriver>, Arc<AtomicBool>) {
        let finished = Arc::new(AtomicBool::new(false));
        (
            Arc::new(SlowDriver {
                finished: Arc::clone(&finished),
            }) as Arc<dyn LlmDriver>,
            finished,
        )
    }

    #[tokio::test]
    async fn engaged_latch_refuses_before_sending() {
        let latch = Arc::new(EmergencyStop::in_memory());
        latch.engage("test", "stop").unwrap();
        let (inner, _) = slow();
        let d = LatchedDriver::wrap(inner, latch);
        assert!(matches!(d.complete(request()).await, Err(LlmError::Halted)));
    }

    #[tokio::test]
    async fn engage_cancels_non_streaming_call_within_a_second() {
        let latch = Arc::new(EmergencyStop::in_memory());
        let (inner, finished) = slow();
        let d = LatchedDriver::wrap(inner, Arc::clone(&latch));
        let call = tokio::spawn(async move { d.complete(request()).await });
        tokio::time::sleep(Duration::from_millis(50)).await;
        latch.engage("test", "stop").unwrap();
        let r = tokio::time::timeout(Duration::from_secs(1), call)
            .await
            .expect("cancelled within a second")
            .unwrap();
        assert!(matches!(r, Err(LlmError::Halted)));
        assert!(!finished.load(Ordering::SeqCst));
    }

    #[tokio::test]
    async fn engage_cancels_streaming_call_within_a_second() {
        let latch = Arc::new(EmergencyStop::in_memory());
        let (inner, finished) = slow();
        let d = LatchedDriver::wrap(inner, Arc::clone(&latch));
        let (tx, _rx) = tokio::sync::mpsc::channel(8);
        let call = tokio::spawn(async move { d.stream(request(), tx).await });
        tokio::time::sleep(Duration::from_millis(50)).await;
        latch.engage("test", "stop").unwrap();
        let r = tokio::time::timeout(Duration::from_secs(1), call)
            .await
            .expect("cancelled within a second")
            .unwrap();
        assert!(matches!(r, Err(LlmError::Halted)));
        assert!(!finished.load(Ordering::SeqCst));
    }

    #[tokio::test]
    async fn released_latch_lets_calls_through_again() {
        let latch = Arc::new(EmergencyStop::in_memory());
        latch.engage("test", "stop").unwrap();
        latch.release().unwrap();
        struct Quick;
        #[async_trait]
        impl LlmDriver for Quick {
            async fn complete(
                &self,
                _r: CompletionRequest,
            ) -> Result<CompletionResponse, LlmError> {
                Ok(CompletionResponse {
                    content: vec![],
                    stop_reason: StopReason::EndTurn,
                    tool_calls: vec![],
                    usage: TokenUsage::default(),
                })
            }
        }
        let d = LatchedDriver::wrap(Arc::new(Quick), latch);
        assert!(d.complete(request()).await.is_ok());
    }
}
