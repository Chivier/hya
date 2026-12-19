#![allow(clippy::unwrap_used)]
//! Keyed requests that race. Each pair the engine takes with one
//! `clientMessageId` (a prompt `CreateTurn` admits under it, a steer, the
//! resume of a settling prompt's steer) is released in both orders at each
//! point the tests hold a request: the key gets at most one record and the
//! answers are those of the two requests one after the other. A request that
//! wrote nothing (noActiveTurn, turnMismatch, notSteerable, busy) counts as
//! the first; one accepted under the key holds it until it is answered; and a
//! prompt admitted under the key is no steer, so a steer with it is invalid
//! until the record replays the same request.

use super::admission::steering_tests::HeldModel;
use super::steer_answer_tests::HoldUserText;
use super::steering::SteerOutcome;
use super::{SessionEngine, fixture, locks::lock};
use crate::core_kernel::CoreError;
use crate::engine::EventBus;
use crate::engine::test_support::{runtime, stand_in_registry};
use crate::provider::ProviderRouter;
use crate::tool::{PermissionModel, PermissionPlane, PermissionPolicy, host_runtime::TurnStart};
use hya_domain::domain::{MessageId, SessionId};
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;
use tokio::sync::{Notify, mpsc};
use tokio_util::sync::CancellationToken;

const K: &str = "k";

/// The second request against the first: the same content and target, other
/// content, or another target.
const VARIANTS: [&str; 3] = ["same", "other content", "other target"];

fn steer_answer(r: Result<SteerOutcome, CoreError>) -> &'static str {
    match r {
        // The receipt of the prompt a CreateTurn recorded under the key.
        Ok(SteerOutcome::Injected { turn, message }) if turn == message => "replayed",
        Ok(SteerOutcome::Injected { .. }) => "injected",
        Ok(SteerOutcome::NoActiveTurn) => "noActiveTurn",
        Ok(SteerOutcome::TurnMismatch) => "turnMismatch",
        Ok(SteerOutcome::NotSteerable) => "notSteerable",
        Err(CoreError::Invalid(_)) => "invalid",
        other => panic!("{other:?}"),
    }
}

#[tokio::test]
async fn racing_requests_with_one_key_leave_one_record_and_answers_of_one_order() {
    tokio::time::timeout(Duration::from_secs(60), async {
        let dir = tempfile::tempdir().unwrap();
        let (tx, _requests) = mpsc::unbounded_channel();
        let hold = Arc::new(HoldUserText::default());
        let engine = SessionEngine::new(
            crate::store::SessionStore::connect_memory().await.unwrap(),
            Arc::new(ProviderRouter::new().with(Arc::new(HeldModel(tx)))),
            runtime(stand_in_registry()),
            PermissionPlane::new(PermissionPolicy::with_mode(PermissionModel::Bypass)).0,
            EventBus::default(),
        )
        .with_pure_context(true)
        .with_hooks(hold.clone());
        let agent = fixture::agent("resident", "fake", dir.path().to_path_buf());
        // A session whose prompt `done` has ended: X for a create, U for a resume.
        let session = async || {
            let s = engine
                .create(fixture::project(
                    None,
                    agent.name.clone(),
                    agent.model.clone(),
                    agent.workdir.to_string_lossy().into_owned(),
                ))
                .await
                .unwrap();
            let x = MessageId::new();
            let ended = engine
                .admit_turn::<CoreError>(s, TurnStart::IfIdle, &CancellationToken::new(), async {
                    engine
                        .admit_user_prompt_with_id(s, x, "done".into())
                        .await
                        .map(Some)
                })
                .await
                .unwrap()
                .unwrap();
            let run =
                engine.run_admitted_turn(ended, &agent, CancellationToken::new(), &[], None, None);
            run.await.unwrap();
            (s, x)
        };
        let records = async |s: SessionId| -> Vec<String> {
            let proj = engine.read_projection_shared(s).await.unwrap();
            let all = proj.extensions.get("hya.steer").and_then(|v| v.as_array());
            all.into_iter()
                .flatten()
                .filter(|e| e["payload"]["clientMessageId"] == K)
                .map(|e| e["kind"].as_str().unwrap().to_owned())
                .collect()
        };
        let steer = async |s: SessionId, turn: MessageId, text: &str| {
            steer_answer(
                engine
                    .steer_turn(s, turn, text.into(), vec![], Some(K.into()))
                    .await,
            )
        };
        let queued = async |s: SessionId, n: usize| {
            for _ in 0..200 {
                let inbox = lock(&engine.turn_gate.state)
                    .active
                    .get(&s)
                    .and_then(|t| t.steering.clone());
                if inbox.is_some_and(|i| lock(&i.state).inputs.len() == n) {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            panic!("{n} inputs never queued");
        };
        let mut failed = Vec::new();
        let mut expect = |cell: String, got: Vec<String>, want: &[&str]| {
            if got != want {
                failed.push(format!("{cell}: got {got:?}, want {want:?}"));
            }
        };

        // CreateTurn P `done` under K, and a steer with K.
        let create = async |s: SessionId, p: MessageId, held: Option<(&Notify, &Notify, bool)>| {
            let admitted = engine
                .admit_prompt_turn::<CoreError>(
                    s,
                    TurnStart::IfIdle,
                    &CancellationToken::new(),
                    p,
                    true,
                    Some(K.into()),
                    async {
                        // Held before the record (`keyed early`) or after it.
                        let wait = async |after: bool| {
                            if let Some((entered, gate, at)) = held
                                && at == after
                            {
                                entered.notify_one();
                                gate.notified().await;
                            }
                        };
                        wait(false).await;
                        let key = K.to_owned();
                        engine
                            .admit_user_prompt_with_key(s, p, "done".into(), vec![], key)
                            .await?;
                        wait(true).await;
                        Ok(Some(p))
                    },
                )
                .await;
            match admitted {
                Ok(Some(t)) => {
                    let run = engine.run_admitted_turn(
                        t,
                        &agent,
                        CancellationToken::new(),
                        &[],
                        None,
                        None,
                    );
                    run.await.unwrap();
                    "opened"
                }
                Err(CoreError::TurnAlreadyActive { .. }) => "busy",
                Err(CoreError::Invalid(_)) => "invalid",
                other => panic!("{other:?}"),
            }
        };
        for at in ["keyed early", "hook", "admitting", "idle"] {
            for v in VARIANTS {
                let (s, x) = session().await;
                let p = MessageId::new();
                let (entered, gate) = (Notify::new(), Notify::new());
                let (target, text) = match v {
                    "same" => (p, "done"),
                    "other content" => (p, "redirect"),
                    _ => (x, "done"),
                };
                // The steer first, with no turn running: it writes nothing.
                let early = if at == "idle" {
                    Some(steer(s, target, text).await)
                } else {
                    None
                };
                hold.armed.store(at == "hook", Ordering::SeqCst);
                let held = match at {
                    "keyed early" => Some((&entered, &gate, false)),
                    "admitting" => Some((&entered, &gate, true)),
                    _ => None,
                };
                let control = async {
                    match at {
                        "hook" => hold.entered.notified().await,
                        "idle" => return early.unwrap(),
                        _ => entered.notified().await,
                    }
                    // Answered while the create is still held.
                    let got = tokio::time::timeout(Duration::from_secs(5), steer(s, target, text));
                    let got = got.await.unwrap_or("waits for the create");
                    if at == "hook" {
                        hold.release.notify_one();
                    } else {
                        gate.notify_one();
                    }
                    got
                };
                let (created, steered) = tokio::join!(create(s, p, held), control);
                // CreateTurn first: a steer with its key is invalid until the
                // record replays the same request.
                let want = match (at, v) {
                    ("idle", _) => "noActiveTurn",
                    ("admitting", "same") => "replayed",
                    _ => "invalid",
                };
                let got = vec![created.into(), steered.into()];
                expect(
                    format!("create held at {at}, steer {v}"),
                    got,
                    &["opened", want],
                );
                expect(
                    format!("create held at {at}, steer {v}: records"),
                    records(s).await,
                    &["opened"],
                );
            }
        }

        // Steers for a running turn P under K: A `redirect` and a second B.
        for at in ["hook", "admitting"] {
            for v in VARIANTS {
                for a_first in [true, false] {
                    let (s, x) = session().await;
                    let cancel = CancellationToken::new();
                    let p = MessageId::new();
                    let (entered, gate) = (Notify::new(), Notify::new());
                    let hook = at == "hook";
                    let run = async {
                        let admitted = engine
                            .admit_prompt_turn::<CoreError>(
                                s,
                                TurnStart::IfIdle,
                                &cancel,
                                p,
                                true,
                                None,
                                async {
                                    engine
                                        .admit_user_prompt_with_id(s, p, "start".into())
                                        .await?;
                                    entered.notify_one();
                                    if !hook {
                                        gate.notified().await;
                                    }
                                    Ok(Some(p))
                                },
                            )
                            .await
                            .unwrap()
                            .unwrap();
                        engine
                            .run_admitted_turn(admitted, &agent, cancel.clone(), &[], None, None)
                            .await
                    };
                    let b = match v {
                        "same" => (p, "redirect"),
                        "other content" => (p, "other"),
                        _ => (x, "redirect"),
                    };
                    let (first, second) = if a_first {
                        ((p, "redirect"), b)
                    } else {
                        (b, (p, "redirect"))
                    };
                    // The first is held in its hook, with the inbox writer, or
                    // queued while P's admission waits; one for another target
                    // is answered at once.
                    let held = first.0 == p;
                    let control = async {
                        entered.notified().await;
                        hold.armed.store(held && hook, Ordering::SeqCst);
                        let first_steer = steer(s, first.0, first.1);
                        let second_steer = async {
                            match (held, hook) {
                                (true, true) => hold.entered.notified().await,
                                (true, false) => queued(s, 1).await,
                                _ => {}
                            }
                            let release = async {
                                if held && hook {
                                    hold.release.notify_one();
                                }
                                if !hook {
                                    gate.notify_one();
                                }
                            };
                            tokio::join!(steer(s, second.0, second.1), release).0
                        };
                        let got = tokio::join!(first_steer, second_steer);
                        cancel.cancel();
                        got
                    };
                    let (_, (first, second)) = tokio::join!(run, control);
                    let order = if a_first { "A first" } else { "B first" };
                    // The first takes the key unless it named another target;
                    // the second then joins the same request or is invalid.
                    let want = match (v, a_first) {
                        ("same", _) => ["injected", "injected"],
                        ("other target", false) => ["turnMismatch", "injected"],
                        _ => ["injected", "invalid"],
                    };
                    expect(
                        format!("steers held at {at}, B {v}, {order}"),
                        vec![first.into(), second.into()],
                        &want,
                    );
                    expect(
                        format!("steers held at {at}, B {v}, {order}: records"),
                        records(s).await,
                        &["applied"],
                    );
                }
            }
        }

        // The resume of U `hold` under K, and a steer with K.
        let resume = async |s: SessionId, u: MessageId, cancel: &CancellationToken| match engine
            .resume_turn_steering(s, u, "hold".into(), vec![], Some(K.into()), cancel)
            .await
        {
            Ok((outcome, admitted)) => (steer_answer(Ok(outcome)), admitted),
            Err(e) => (steer_answer(Err(e)), None),
        };
        for at in ["hook", "model", "idle"] {
            for v in VARIANTS {
                let (s, u) = session().await;
                let cancel = CancellationToken::new();
                let (target, text) = match v {
                    "same" => (u, "hold"),
                    "other content" => (u, "other"),
                    _ => (MessageId::new(), "hold"),
                };
                let early = if at == "idle" {
                    Some(steer(s, target, text).await)
                } else {
                    None
                };
                hold.armed.store(at == "hook", Ordering::SeqCst);
                let (resumed_tx, resumed) = tokio::sync::oneshot::channel();
                let resumed_run = async {
                    let (answer, admitted) = resume(s, u, &cancel).await;
                    let _ = resumed_tx.send(());
                    if let Some(admitted) = admitted {
                        // Its run holds in the model until cancelled.
                        let run = engine.run_admitted_turn(
                            admitted,
                            &agent,
                            cancel.clone(),
                            &[],
                            None,
                            None,
                        );
                        let _ = run.await;
                    }
                    answer
                };
                let control = async {
                    let during = if at == "hook" {
                        hold.entered.notified().await;
                        let got =
                            tokio::time::timeout(Duration::from_secs(5), steer(s, target, text));
                        let got = got.await.unwrap_or("waits for the resume");
                        hold.release.notify_one();
                        Some(got)
                    } else {
                        early
                    };
                    resumed.await.unwrap();
                    let got = match during {
                        Some(got) => got,
                        None => steer(s, target, text).await,
                    };
                    cancel.cancel();
                    got
                };
                let (resumed, steered) = tokio::join!(resumed_run, control);
                // A steer while the resume holds the session without an inbox,
                // or before it, writes nothing; after the record it replays the
                // same request and other content or target is invalid.
                let want = match (at, v) {
                    ("hook", "other target") => "turnMismatch",
                    ("hook", _) => "notSteerable",
                    ("idle", _) => "noActiveTurn",
                    (_, "same") => "injected",
                    _ => "invalid",
                };
                expect(
                    format!("resume at {at}, steer {v}"),
                    vec![resumed.into(), steered.into()],
                    &["injected", want],
                );
                expect(
                    format!("resume at {at}, steer {v}: records"),
                    records(s).await,
                    &["applied"],
                );
            }
        }

        // A steer accepted under K for another running turn Q, held in its
        // hook, comes first: a create or a resume with K is refused while Q
        // holds the session, and once Q ends, K names Q's steer.
        for other in ["create", "resume"] {
            let (s, u) = session().await;
            let cancel = CancellationToken::new();
            let q = MessageId::new();
            let admitted = engine
                .admit_prompt_turn::<CoreError>(
                    s,
                    TurnStart::IfIdle,
                    &cancel,
                    q,
                    true,
                    None,
                    async {
                        engine
                            .admit_user_prompt_with_id(s, q, "start".into())
                            .await
                            .map(Some)
                    },
                )
                .await
                .unwrap()
                .unwrap();
            let run = engine.run_admitted_turn(admitted, &agent, cancel.clone(), &[], None, None);
            let try_other = async || match other {
                "create" => create(s, MessageId::new(), None).await,
                _ => resume(s, u, &CancellationToken::new()).await.0,
            };
            hold.armed.store(true, Ordering::SeqCst);
            let control = async {
                let second = async {
                    hold.entered.notified().await;
                    let during = try_other().await;
                    hold.release.notify_one();
                    during
                };
                tokio::join!(steer(s, q, "redirect"), second)
            };
            let (run, (first, during)) = tokio::join!(run, control);
            run.unwrap();
            let after = try_other().await;
            let want = if other == "create" {
                "busy"
            } else {
                "notSteerable"
            };
            let got = vec![first.into(), during.into(), after.into()];
            expect(
                format!("steer held in Q, then {other}"),
                got,
                &["injected", want, "invalid"],
            );
            expect(
                format!("steer held in Q, then {other}: records"),
                records(s).await,
                &["applied"],
            );
        }

        assert!(failed.is_empty(), "failing cells:\n{}", failed.join("\n"));
    })
    .await
    .unwrap();
}
