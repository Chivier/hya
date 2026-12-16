use hya_domain::domain::{QuestionRequestId, SessionId};
use thiserror::Error;
use tokio::sync::{mpsc, oneshot};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct QuestionOption {
    pub label: String,
    pub description: String,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct QuestionInfo {
    pub question: String,
    pub header: String,
    pub options: Vec<QuestionOption>,
    pub multiple: bool,
    pub custom: Option<bool>,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct QuestionPrompt {
    pub info: QuestionInfo,
    pub kind: QuestionKind,
}
pub struct QuestionRequest {
    pub id: QuestionRequestId,
    pub session: Option<SessionId>,
    pub prompt: String,
    pub info: QuestionInfo,
    pub kind: QuestionKind,
    pub questions: Vec<QuestionPrompt>,
    pub reply: QuestionReply,
}
#[derive(Clone)]
pub struct InteractionPlane {
    asks: mpsc::UnboundedSender<QuestionRequest>,
    session: Option<SessionId>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum QuestionKind {
    FreeText {
        default: Option<String>,
    },
    Select {
        options: Vec<String>,
        allow_custom: bool,
    },
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum QuestionAnswer {
    Selected(usize),
    SelectedMany(Vec<usize>),
    FreeText(String),
    Cancelled,
}
pub enum QuestionReply {
    Single(oneshot::Sender<Result<QuestionAnswer, InteractionError>>),
    Many(oneshot::Sender<Result<Vec<QuestionAnswer>, InteractionError>>),
}
#[derive(Error, Debug)]
pub enum InteractionError {
    #[error("interaction channel unavailable")]
    Unavailable,
    #[error("{0}")]
    Unsupported(String),
}

impl QuestionInfo {
    pub fn from_prompt_kind(prompt: &str, kind: &QuestionKind) -> Self {
        let t = prompt.trim();
        let header = if t.is_empty() {
            "Question".into()
        } else {
            t.chars().take(30).collect()
        };
        let (options, custom) = match kind {
            QuestionKind::FreeText { .. } => (Vec::new(), Some(true)),
            QuestionKind::Select {
                options,
                allow_custom,
            } => (
                options
                    .iter()
                    .map(|l| QuestionOption {
                        label: l.clone(),
                        description: String::new(),
                    })
                    .collect(),
                (*allow_custom).then_some(true),
            ),
        };
        Self {
            question: prompt.into(),
            header,
            options,
            multiple: false,
            custom,
        }
    }
}

impl QuestionPrompt {
    pub fn new(info: QuestionInfo, kind: QuestionKind) -> Self {
        Self { info, kind }
    }
}

impl QuestionReply {
    /// The asker stopped waiting (its tool call was cancelled).
    pub fn is_closed(&self) -> bool {
        match self {
            Self::Single(tx) => tx.is_closed(),
            Self::Many(tx) => tx.is_closed(),
        }
    }
    pub fn send_many(self, answers: Result<Vec<QuestionAnswer>, InteractionError>) -> bool {
        match self {
            Self::Single(tx) => tx
                .send(answers.map(|a| a.into_iter().next().unwrap_or(QuestionAnswer::Cancelled)))
                .is_ok(),
            Self::Many(tx) => tx.send(answers).is_ok(),
        }
    }
}

impl InteractionPlane {
    pub fn new() -> (Self, mpsc::UnboundedReceiver<QuestionRequest>) {
        let (asks, rx) = mpsc::unbounded_channel();
        (
            Self {
                asks,
                session: None,
            },
            rx,
        )
    }
    getters! { pub fn is_available -> bool: |s| !s.asks.is_closed(); }
    clone_setters! { pub fn for_session(s: SessionId) { session = Some(s); } }
    pub async fn ask(
        &self,
        prompt: String,
        kind: QuestionKind,
    ) -> Result<QuestionAnswer, InteractionError> {
        self.ask_with_info(QuestionInfo::from_prompt_kind(&prompt, &kind), kind)
            .await
    }
    pub async fn ask_with_info(
        &self,
        info: QuestionInfo,
        kind: QuestionKind,
    ) -> Result<QuestionAnswer, InteractionError> {
        Ok(self
            .ask_many(vec![QuestionPrompt::new(info, kind)])
            .await?
            .pop()
            .unwrap_or(QuestionAnswer::Cancelled))
    }
    pub async fn ask_many(
        &self,
        questions: Vec<QuestionPrompt>,
    ) -> Result<Vec<QuestionAnswer>, InteractionError> {
        let Some(first) = questions.first().cloned() else {
            return Ok(Vec::new());
        };
        let (tx, rx) = oneshot::channel();
        let req = QuestionRequest {
            id: QuestionRequestId::new(),
            session: self.session,
            prompt: first.info.question.clone(),
            info: first.info,
            kind: first.kind,
            questions,
            reply: QuestionReply::Many(tx),
        };
        self.asks
            .send(req)
            .map_err(|_| InteractionError::Unavailable)?;
        rx.await.map_err(|_| InteractionError::Unavailable)?
    }
}
