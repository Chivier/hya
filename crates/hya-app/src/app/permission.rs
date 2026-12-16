//! Headless permission helper for non-interactive backend modes.

use crate::tool::{AskRequest, Decision};

pub fn spawn_reject_responder(
    mut asks: tokio::sync::mpsc::UnboundedReceiver<AskRequest>,
) -> tokio::task::JoinHandle<()> {
    crate::app::runtime::spawn_service("reject_responder", async move {
        while let Some(req) = asks.recv().await {
            let _ = req.reply.send(Decision::Reject { feedback: None });
        }
    })
}
