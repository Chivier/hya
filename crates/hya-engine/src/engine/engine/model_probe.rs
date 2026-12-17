//! A minimal completion request used to probe the current provider snapshot.
use super::SessionEngine;
use crate::provider::{CompletionRequest, ProviderError};
use futures::StreamExt as _;
use hya_domain::domain::{
    Event, FinishReason, Message, MessageId, ModelRef, Part, PartId, SessionId,
};

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct ModelProbeReply {
    pub text: String,
    pub finish: Option<FinishReason>,
}

impl SessionEngine {
    pub async fn probe_model(
        &self,
        model: &ModelRef,
        max_output_tokens: u32,
    ) -> Result<ModelProbeReply, ProviderError> {
        let req = CompletionRequest {
            model: model.clone(),
            system: None,
            messages: vec![Message::User {
                id: MessageId::new(),
                parts: vec![Part::Text {
                    id: PartId::new(),
                    text: "hi".into(),
                }],
            }],
            tools: Vec::new(),
            temperature: None,
            max_output_tokens: Some(max_output_tokens.max(1)),
            reasoning: None,
            headers: Default::default(),
            account_selector: None,
            skip_transient_retry: false,
        };
        let _permit = self
            .admit_unbound_stream(&tokio_util::sync::CancellationToken::new())
            .await
            .map_err(|e| ProviderError::Http(e.to_string()))?;
        let (mut stream, mut reply) = (
            self.provider_router()
                .stream(req, SessionId::new(), MessageId::new())
                .await?,
            ModelProbeReply::default(),
        );
        while let Some(item) = stream.next().await {
            match item? {
                Event::TextDelta { delta, .. } => reply.text.push_str(&delta),
                Event::MessageFinished { finish, .. } => reply.finish = Some(finish),
                _ => {}
            }
        }
        if reply.finish == Some(FinishReason::Error) {
            return Err(ProviderError::Http(
                "provider finished the probe with an error".into(),
            ));
        }
        Ok(reply)
    }
}
