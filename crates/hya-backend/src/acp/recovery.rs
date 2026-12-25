//! A waiting editor owns no daemon turn. Only a separate, targeted command
//! can stop the turn the editor saw when it cancelled its wait.
use super::*;

pub(super) const COMMAND: &str = "hya-stop-turn";

pub(super) fn command() -> AvailableCommand {
    AvailableCommand::new(
        COMMAND,
        "Stop the running turn identified when you cancelled a wait",
    )
    .input(AvailableCommandInput::Unstructured(
        UnstructuredCommandInput::new("turn ID"),
    ))
}

async fn running_turn(s: &Session) -> Option<String> {
    // Load and idle streaming keep just the latest user message in the mirror.
    // It can be a steer. WaitTurn resolves it to the admitted ID and, unlike
    // session busy or GetTurn, checks that turn's own pending completion.
    let message = lock(&s.observed)
        .0
        .messages()
        .into_iter()
        .find(|m| m.role == Role::User as i32)?
        .id
        .clone();
    let info = s
        .sdk()
        .wait_turn(&s.id, &message, Duration::from_millis(1))
        .await
        .ok()?;
    (info.session == s.id && info.state() == TurnState::Running && !info.id.is_empty())
        .then_some(info.id)
}

pub(super) async fn cancelled_wait(s: &Session, client: &Editor, wants: u8) {
    // Feedback is best effort. An unresponsive daemon must not hold up Stop.
    let target = tokio::time::timeout(Duration::from_secs(1), running_turn(s))
        .await
        .ok()
        .flatten();
    if s.is_closed() {
        return;
    }
    let detail = match &target {
        Some(id) => format!(
            "Turn {id} is still running. It may belong to another client. \
             To stop it and its background work, send `/{COMMAND} {id}` here, \
             then resend your message."
        ),
        None => "Other work may still be running. Reload the session to check it \
                 before retrying your message."
            .to_owned(),
    };
    *lock(&s.stop_target) = target;
    let title = "Cancelled only the wait. Your message was not submitted.";
    let update = if wants & 4 != 0 {
        SessionUpdate::Notice(Notice::new(NoticeSeverity::Warning, title).description(detail))
    } else {
        SessionUpdate::AgentMessageChunk(ContentChunk::new(format!("{title} {detail}").into()))
    };
    let _ = s.send(client, update);
}

pub(super) async fn stop(
    s: &Session,
    client: &Editor,
    id: &str,
    cancel: &CancellationToken,
) -> Result<PromptResponse> {
    if lock(&s.stop_target)
        .take_if(|offered| offered == id)
        .is_none()
    {
        return Err(inv(format!(
            "Use /{COMMAND} with the exact turn ID offered after cancelling a wait in this session."
        )));
    }
    tokio::select! {
        biased;
        () = cancel.cancelled() => return Ok(PromptResponse::new(StopReason::Cancelled)),
        r = s.rebind(false, false) => r?,
    }
    // The owner checks the ID atomically, including during daemon handoff.
    // Never retry the write or fall back to a session-wide cancellation.
    let info = ok(s.sdk().cancel_matching_turn(&s.id, id).await)?;
    let text = if info.state() == TurnState::Cancelled {
        format!("Cancellation requested for turn {id}. Resend your message to continue.")
    } else {
        format!("Turn {id} is no longer current. No other turn was stopped.")
    };
    s.send(
        client,
        SessionUpdate::AgentMessageChunk(ContentChunk::new(text.into())),
    )?;
    Ok(PromptResponse::new(StopReason::EndTurn))
}
