#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::sync::Arc;

use hya_bus::reducer::Reducer;
use hya_bus::{ActorEpoch, AgentName, Event, MemberId, Projection, SessionId};
use hya_bus::{Envelope, EventSeq};
use serde_json::{Value, json};

use super::TeamReducer;
use crate::model::{
    AgentArchived, AgentRegistered, AgentRestarted, ArchiveReason, CHANNELS_BUNDLE_ID, Fact,
    MemberRunStatus, MemberSpawned, ReportOutcome, ResidentWorkFinished, ResidentWorkStarted,
    SubagentMode, SubagentReported, TeamState,
};

fn fold(events: &[Event]) -> TeamState {
    let mut state = Arc::new(TeamState::default());
    for (index, event) in events.iter().enumerate() {
        let row = Envelope {
            seq: EventSeq(index as u64 + 1),
            ts_millis: 0,
            event: event.clone(),
        };
        if let Some(next) = TeamReducer
            .apply(1, Arc::clone(&state), &[row])
            .unwrap()
            .state
        {
            state = Arc::new(next);
        }
        let view = TeamReducer.read(&state, None).unwrap();
        assert_eq!(
            serde_json::to_string(&view).unwrap(),
            serde_json::to_string(&state).unwrap(),
        );
    }
    Arc::unwrap_or_clone(state)
}

/// A team log folds to its roster, archive, member rows, cursors, and unread
/// mail; a revived member restarts from its inbox at revival. Logs the core
/// supervisor wrote are pinned against its recorded projections by
/// `tests/it/replay.rs`.
#[test]
fn a_team_log_folds_roster_archive_members_cursors_and_unread_mail() {
    let root = SessionId::new();
    let child = SessionId::new();
    let member = MemberId::new();
    let group = "announce-abcdefgh".to_string();
    let dm = "DM-abcdefgh".to_string();
    let lead = "main".to_string();
    let worker = "main/hya-task-ab".to_string();
    let epoch = ActorEpoch::INITIAL;
    let channels = |kind: &str, payload: Value| Event::Extension {
        session: root,
        bundle: CHANNELS_BUNDLE_ID.to_owned(),
        kind: kind.to_owned(),
        payload,
    };
    let mail = |from: &str, body: &str| {
        channels(
            "mail_sent",
            json!({"from": from, "to": {"kind": "channel", "id": dm}, "kind": "message", "body": body}),
        )
    };
    let registered = |agent_session, handle: &str, parent: Option<&str>, agent, mode| {
        Fact::AgentRegistered(AgentRegistered {
            agent_session,
            handle: handle.into(),
            parent: parent.map(str::to_owned),
            agent_type: AgentName::new(agent),
            mode,
        })
        .into_event(root)
    };
    let events = vec![
        registered(root, &lead, None, "build", SubagentMode::Transient),
        Fact::MemberSpawned(MemberSpawned {
            member,
            child: Some(child),
            subagent_type: AgentName::new("hya-task"),
            description: "look".into(),
            depth: 1,
            directive: "look around".into(),
            tool_call: None,
        })
        .into_event(root),
        registered(
            child,
            "hya-task-ab",
            Some(&lead),
            "hya-task",
            SubagentMode::Resident,
        ),
        channels(
            "channel_created",
            json!({"channel": group, "kind": "group", "unit": lead, "members": [lead, worker]}),
        ),
        channels(
            "channel_created",
            json!({"channel": dm, "kind": "dm", "members": [lead, worker]}),
        ),
        mail("main", "look around"),
        Fact::ResidentWorkStarted(ResidentWorkStarted {
            actor_session: child,
            handle: worker.clone(),
            epoch,
            inbox_through: 1,
        })
        .into_event(root),
        mail("main", "also check docs"),
        Fact::ResidentWorkFinished(ResidentWorkFinished {
            handle: worker.clone(),
            epoch,
            inbox_through: 1,
        })
        .into_event(root),
        mail(&worker, "done: found it"),
        channels("mail_consumed", json!({"handle": lead, "through": 1})),
        Fact::SubagentReported(SubagentReported {
            member,
            child,
            handle: worker.clone(),
            outcome: ReportOutcome::Done,
            report: "found it".into(),
        })
        .into_event(root),
        Fact::AgentArchived(AgentArchived {
            handle: worker.clone(),
            child,
            reason: ArchiveReason::Reported,
        })
        .into_event(root),
        mail("main", "one more thing"),
        registered(
            child,
            "hya-task-ab",
            Some(&lead),
            "hya-task",
            SubagentMode::Resident,
        ),
        Fact::AgentRestarted(AgentRestarted {
            handle: worker.clone(),
            child,
            epoch: ActorEpoch::from_storage(2),
        })
        .into_event(root),
        mail("main", "after revival"),
    ];

    let team = fold(&events);
    assert_eq!(
        team.roster.keys().cloned().collect::<Vec<_>>(),
        [lead.clone(), worker.clone()]
    );
    assert!(team.archived.is_empty(), "the revival left the archive");
    assert_eq!(team.roster[&worker].session, child);
    assert_eq!(team.members.len(), 1);
    assert_eq!(team.members[0].status, MemberRunStatus::Done);
    assert_eq!(team.members[0].summary, "found it");
    assert_eq!(team.members[0].directive, "look around");
    assert!(
        team.channels[&group].members.contains(&worker),
        "the revived member rejoins its unit group"
    );
    assert_eq!((team.inbox_len(&lead), team.inbox_len(&worker)), (5, 5));
    // The revival starts the member at its inbox then; the lead read through 1.
    assert_eq!((team.cursor(&lead), team.cursor(&worker)), (1, 4));
    let unread = |handle: &str| {
        team.unread(handle, team.cursor(handle))
            .map(|mail| mail.body.clone())
            .collect::<Vec<_>>()
    };
    assert_eq!(unread(&lead), ["done: found it"]);
    assert_eq!(unread(&worker), ["after revival"]);
    assert!(
        team.inboxes[&lead].base >= 1,
        "acknowledged mail is dropped from the folded inbox"
    );
}

#[test]
fn undecodable_team_state_is_an_error_not_an_empty_team() {
    let mut projection = Projection::default();
    assert!(TeamState::of(&projection).unwrap().members.is_empty());
    projection.extensions.insert(
        crate::model::BUNDLE_ID.to_owned(),
        serde_json::json!({ "members": 5 }),
    );
    let error = TeamState::of(&projection).unwrap_err();
    assert!(error.to_string().contains("undecodable"), "{error}");
}
