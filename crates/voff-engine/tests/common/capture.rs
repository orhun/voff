//! A provider wrapper that keeps every request it forwards, and can hang
//! once at a chosen request so a test can kill the process there.
use super::Team;
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};
use tokio::sync::{Mutex, Notify};
use tokio_util::sync::CancellationToken;
use voff_provider::*;

pub type HangWhen = dyn Fn(&CanonicalRequest, usize) -> bool + Send + Sync;

pub struct Capture {
    pub team: Arc<Team>,
    pub requests: Mutex<Vec<CanonicalRequest>>,
    hang_when: Option<Box<HangWhen>>,
    hung: AtomicBool,
    pub entered: Arc<Notify>,
}

impl Capture {
    pub fn new(team: Arc<Team>) -> Self {
        Self {
            team,
            requests: Mutex::new(vec![]),
            hang_when: None,
            hung: AtomicBool::new(false),
            entered: Arc::new(Notify::new()),
        }
    }

    /// Never answer the first request for which `when(request, index)`
    /// holds (index counts earlier requests).
    pub fn hanging(
        team: Arc<Team>,
        when: impl Fn(&CanonicalRequest, usize) -> bool + Send + Sync + 'static,
    ) -> Self {
        Self {
            hang_when: Some(Box::new(when)),
            ..Self::new(team)
        }
    }

    pub async fn work_requests(&self) -> Vec<CanonicalRequest> {
        self.requests
            .lock()
            .await
            .iter()
            .filter(|r| !r.tools.iter().any(|t| t.name == "workflow.decide"))
            .cloned()
            .collect()
    }
}

/// All message contents of a request, joined.
pub fn text(request: &CanonicalRequest) -> String {
    request
        .messages
        .iter()
        .map(|m| m.content.as_str())
        .collect::<Vec<_>>()
        .join("\n")
}

#[async_trait::async_trait]
impl ModelProvider for Capture {
    fn descriptor(&self) -> ProviderDescriptor {
        self.team.descriptor()
    }
    async fn models(&self) -> Result<Vec<ModelDescriptor>, ProviderError> {
        self.team.models().await
    }
    async fn start(
        &self,
        request: CanonicalRequest,
        sink: ProviderEventSink,
        cancel: CancellationToken,
    ) -> Result<ProviderCompletion, ProviderError> {
        let index = {
            let mut requests = self.requests.lock().await;
            requests.push(request.clone());
            requests.len() - 1
        };
        if let Some(when) = &self.hang_when
            && when(&request, index)
            && !self.hung.swap(true, Ordering::SeqCst)
        {
            self.entered.notify_one();
            std::future::pending::<()>().await;
        }
        self.team.start(request, sink, cancel).await
    }
}
