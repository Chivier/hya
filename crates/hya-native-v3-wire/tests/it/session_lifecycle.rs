//! Session lifecycle: archive, ephemeral, project/kind, and strong IDs.

#![allow(clippy::expect_used, clippy::unwrap_used)]

use hya_native_v3_wire::domain::{
    AgentName, Envelope, Event, EventSeq, MessageId, ModelRef, OperationId, ProjectId, Projection,
    Role, SessionArchiveError, SessionId, SessionKind, ToolCallId, session_archive_event,
};
use uuid::Uuid;

fn env(seq: u64, event: Event) -> Envelope {
    Envelope {
        seq: EventSeq(seq),
        ts_millis: 0,
        event,
    }
}
fn created(session: SessionId, parent: Option<SessionId>) -> Event {
    Event::SessionCreated {
        session,
        parent,
        agent: AgentName::new("build"),
        model: ModelRef::new("fake"),
        workdir: "/tmp".into(),
        project: None,
        kind: SessionKind::Project,
    }
}

#[test]
fn session_archive_and_root_only_idempotency() {
    let (root, child) = (SessionId::new(), SessionId::new());
    assert_eq!(
        session_archive_event(&Projection::default(), true, 10),
        Err(SessionArchiveError::NotFound)
    );
    let child_proj = Projection::from_events(&[env(1, created(child, Some(root)))]);
    assert_eq!(
        session_archive_event(&child_proj, true, 10),
        Err(SessionArchiveError::NotRoot)
    );
    assert_eq!(session_archive_event(&child_proj, false, 10), Ok(None));

    let fresh = Projection::from_events(&[env(1, created(root, None))]);
    assert_eq!(session_archive_event(&fresh, false, 10), Ok(None));
    let archive = session_archive_event(&fresh, true, 1_700_000_000_123)
        .unwrap()
        .unwrap();
    let mut p = fresh.clone();
    p.apply(&env(2, archive));
    assert!(p.session.is_archived());
    assert_eq!(p.session.archived_at_millis(), Some(1_700_000_000_123));
    assert_eq!(session_archive_event(&p, true, 20), Ok(None));

    let unarchive = session_archive_event(&p, false, 20).unwrap().unwrap();
    assert_eq!(unarchive, Event::SessionUnarchived { session: root });
    p.apply(&env(3, unarchive));
    assert!(!p.session.is_archived());
    assert_eq!(p.session.archived_at_millis(), None);
}

#[test]
fn session_ephemeral_mark_clearing_and_snapshot() {
    let session = SessionId::new();
    let base = vec![
        env(1, created(session, None)),
        env(
            2,
            Event::SessionEphemeralSet {
                session,
                ephemeral: true,
            },
        ),
    ];
    let p = Projection::from_events(&base);
    assert!(p.session.ephemeral);
    assert_eq!(
        Projection::decode_snapshot(&p.encode_snapshot().unwrap()).unwrap(),
        p
    );

    let plain = Projection::from_events(&[env(1, created(session, None))]);
    assert!(!plain.session.ephemeral);
    assert!(
        serde_json::to_value(&plain).unwrap()["session"]
            .get("ephemeral")
            .is_none()
    );

    for used in [
        crate::events::started(session, MessageId::new(), Role::User),
        crate::events::title(session, "Named".into()),
        crate::events::archive(session, serde_json::Number::from(1_700_000_000_000_i64)),
        Event::SessionEphemeralSet {
            session,
            ephemeral: false,
        },
    ] {
        let mut log = base.clone();
        log.push(env(3, used));
        let mut folded = Projection::from_events(&log);
        assert!(!folded.session.ephemeral);
        folded.apply(&env(4, Event::SessionUnarchived { session }));
        assert!(!folded.session.ephemeral);
    }
}

#[test]
fn session_project_kind_and_ids() {
    let session = SessionId::new();
    let legacy: Event = serde_json::from_value(serde_json::json!({
        "type": "session_created", "session": session.to_string(),
        "parent": null, "agent": "build", "model": "fake/model", "workdir": "/tmp/old",
    }))
    .unwrap();
    let p_old = Projection::from_events(&[env(1, legacy)]);
    assert_eq!(
        (p_old.session.project, p_old.session.kind),
        (None, SessionKind::Project)
    );

    let project = ProjectId::from_uuid(Uuid::from_u128(7));
    for (proj, kind) in [
        (Some(project), SessionKind::Project),
        (None, SessionKind::Temporary),
    ] {
        let ev = Event::SessionCreated {
            session,
            parent: None,
            agent: "build".into(),
            model: "fake/model".into(),
            workdir: "/repo".into(),
            project: proj,
            kind,
        };
        let back: Event = serde_json::from_value(serde_json::to_value(&ev).unwrap()).unwrap();
        assert_eq!(back, ev);
        let folded = Projection::from_events(&[env(1, back)]);
        assert_eq!((folded.session.project, folded.session.kind), (proj, kind));
    }

    // ProjectId, SessionId, and OperationId formats.
    let pid = ProjectId::from_uuid(Uuid::from_u128(42));
    assert!(pid.to_string().starts_with("prj_"));
    assert_eq!(pid.to_string().parse::<ProjectId>().unwrap(), pid);
    assert_eq!(pid.as_uuid().to_string().parse::<ProjectId>().unwrap(), pid);

    let fixed: SessionId = "hysec_ABCDEFGHIJKLMNOPQRST".parse().unwrap();
    assert_eq!(fixed.storage_key(), b"hysec_ABCDEFGHIJKLMNOPQRST".to_vec());
    assert_eq!(
        serde_json::from_str::<SessionId>(&serde_json::to_string(&fixed).unwrap()).unwrap(),
        fixed
    );
    for bad in [
        "ses_018f032a3d2f7a21a05c2e61fc57dced",
        "hysec_SHORT",
        "hysec_ABCDEFGHIJKLMNO!!!!",
    ] {
        assert!(bad.parse::<SessionId>().is_err(), "{bad}");
    }

    let tc =
        ToolCallId::from_uuid(Uuid::parse_str("018f032a-3d2f-7a21-a05c-2e61fc57dced").unwrap());
    let op = OperationId::from_tool_call(tc);
    assert_eq!(
        op.as_uuid(),
        Uuid::parse_str("ae7328b6-077c-513b-aa80-f92ade328fb5").unwrap()
    );
    assert_eq!(OperationId::from_tool_call(tc), op);
}
