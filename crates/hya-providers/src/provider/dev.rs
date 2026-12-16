use async_trait::async_trait;
use futures::stream;
use hya_domain::domain::{
    Event, FinishReason, Message, MessageId, ModelRef, Part, PartId, Role, SessionId,
};
use hya_model::provider::{
    Capabilities, CompletionRequest, EventStream, ModelCatalogSource, Provider, ProviderError,
    ProviderModel,
};

#[derive(Default)]
pub struct DevProvider;
impl DevProvider {
    #[must_use]
    pub fn new() -> Self {
        Self
    }
}

#[async_trait]
impl Provider for DevProvider {
    fn id(&self) -> &str {
        "hya"
    }

    fn capabilities(&self, m: &ModelRef) -> Option<Capabilities> {
        (m.as_str() == "hya/offline").then(|| Capabilities {
            streaming_tool_calls: true,
            ..Capabilities::default()
        })
    }

    fn catalog(&self) -> Vec<ProviderModel> {
        vec![ProviderModel {
            provider_id: "hya".into(),
            model_id: "offline".into(),
            capabilities: Capabilities {
                streaming_tool_calls: true,
                ..Capabilities::default()
            },
            reasoning_variants: Vec::new(),
            reasoning_default: None,
            reasoning: Some(false),
            display_name: None,
            source: ModelCatalogSource::Offline,
        }]
    }

    async fn stream(
        &self,
        req: CompletionRequest,
        session: SessionId,
        message: MessageId,
    ) -> Result<EventStream, ProviderError> {
        let notice = "No live provider is available. Configure a provider to continue.";
        let user: String = req
            .messages
            .iter()
            .rev()
            .find_map(|m| match m {
                Message::User { parts, .. } => Some(
                    parts
                        .iter()
                        .filter_map(|p| match p {
                            Part::Text { text, .. } => Some(text.as_str()),
                            _ => None,
                        })
                        .collect::<String>(),
                ),
                _ => None,
            })
            .unwrap_or_default();
        let delta = if user.trim().is_empty() {
            notice.into()
        } else {
            format!("{user}\n\n{notice}")
        };
        let part = PartId::new();
        Ok(Box::pin(stream::iter(
            [
                Event::TextStart {
                    session,
                    message,
                    part,
                },
                Event::TextDelta {
                    session,
                    message,
                    part,
                    delta,
                },
                Event::TextEnd {
                    session,
                    message,
                    part,
                },
                Event::MessageFinished {
                    session,
                    message,
                    role: Role::Assistant,
                    finish: FinishReason::Stop,
                    tokens: None,
                    cause: None,
                },
            ]
            .into_iter()
            .map(Ok),
        )))
    }
}
