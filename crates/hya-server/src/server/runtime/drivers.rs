//! Background observation runs for the lifetime of one assembled server.
use super::{ServerState, SharedState};
use crate::app::sessions::retention::ReapPlan;
use crate::engine::SessionActivityObserver;
use crate::server::{
    busy::BusyIndex,
    watchers::{Check, Wait},
};
use hya_app::app::runs::BusyUpdate;
use hya_session::store::{SessionPlacementChange, SessionPlacementObserver};
use std::sync::Arc;
use tokio::sync::mpsc;

fn spawn_reaper(state: SharedState) {
    let Some(mut checks) = state.watchers.claim_receiver() else {
        return;
    };
    let st = state.clone();
    state.spawn_background(async move {
        let scan = async {
            st.sessions()
                .scan_unwatched(|session| st.watchers.schedule(session, Wait::Startup))
                .await;
        };
        let drive = async {
            while let Some(c) = checks.recv().await {
                let s = st.clone();
                st.spawn_background(async move {
                    let g = s.ephemeral_grace;
                    let d = match c.wait {
                        Wait::Unwatched => g.unwatched,
                        Wait::Unclaimed => g.unclaimed,
                        Wait::Startup => g.startup,
                    };
                    tokio::time::sleep(d).await;
                    reap(&s, c).await;
                });
            }
        };
        tokio::join!(scan, drive);
    });
}

async fn reap(st: &ServerState, c: Check) {
    if !st.watchers.current(&c) {
        return;
    }
    let pending_leaf = match st.sessions().prepare_reap(c.session).await {
        Ok(ReapPlan::Keep) => {
            st.watchers.forget(&c);
            return;
        }
        Ok(ReapPlan::Retry) => {
            st.watchers.schedule(c.session, Wait::Unwatched);
            return;
        }
        Ok(ReapPlan::TemporaryChat) => None,
        Ok(ReapPlan::Ephemeral(leaf)) => Some(leaf),
        Err(error) => {
            tracing::warn!(session = %c.session, %error, "ephemeral reap retries after an eligibility check failure");
            st.watchers.schedule(c.session, Wait::Unwatched);
            return;
        }
    };
    // Recheck after awaiting the log. A viewer may have joined during preparation.
    let Some(mut guard) = st.watchers.begin_reap(&c) else {
        return;
    };
    let removed = match pending_leaf {
        None => st.delete_session(c.session).await.is_ok(),
        Some(leaf) => match leaf.commit(|| st.forget_sessions(&[c.session])).await {
            Ok(done) => done,
            Err(error) => {
                tracing::warn!(session = %c.session, %error, "ephemeral reap retries after a delete failure");
                false
            }
        },
    };
    if removed {
        guard.mark_removed();
    } else {
        drop(guard);
        st.watchers.schedule(c.session, Wait::Unwatched);
    }
}

fn spawn_busy_tracker(state: &SharedState, mut updates: mpsc::UnboundedReceiver<BusyUpdate>) {
    let tx = state.busy_updates.clone();
    let parents = state.session_index.parents.clone();
    let placement: Arc<SessionPlacementObserver> = Arc::new(move |c| {
        match c {
            SessionPlacementChange::Created(s, par, _) => parents.record_parent(s, par),
            SessionPlacementChange::Deleted(s) => parents.forget_session(s),
            SessionPlacementChange::Archived(_, _, _) => {}
        }
        let _ = tx.send(BusyUpdate::Placement(c));
    });
    state.store().observe_session_placements(&placement);
    let tx = state.busy_updates.clone();
    let activity: Arc<SessionActivityObserver> = Arc::new(move |a| {
        let _ = tx.send(BusyUpdate::Engine(a));
    });
    state.engine.observe_session_activity(&activity);
    state.runs.observe_busy(state.busy_updates.clone());
    let st = state.clone();
    state.spawn_background(async move {
        let _keep = (placement, activity);
        let Ok(rows) = st.store().session_placements().await else {
            return;
        };
        let mut index = BusyIndex::new(rows);
        while let Some(update) = updates.recv().await {
            let change = index.observe(update);
            if let Some(projects) = change.projects {
                st.busy_projects.store(Arc::new(projects));
            }
            if change.refresh {
                st.notify_projects_updated();
            }
            if let Some(notice) = change.session {
                let _ = st.session_list.send(notice);
            }
        }
    });
}

pub(super) fn spawn_background_drivers(
    state: &SharedState,
    busy_updates: mpsc::UnboundedReceiver<BusyUpdate>,
) {
    spawn_busy_tracker(state, busy_updates);
    let mut inv = state.engine.subscribe_catalog_scope_invalidations();
    let catalog = state.controls.catalog().clone();
    state.spawn_background(async move {
        use tokio::sync::broadcast::error::RecvError;
        loop {
            let project = match inv.recv().await {
                Ok(crate::engine::ScopeKey::Project(p)) => Some(p),
                Ok(_) | Err(RecvError::Lagged(_)) => None,
                Err(RecvError::Closed) => break,
            };
            catalog.publish(project, 0, false);
        }
    });
    spawn_reaper(state.clone());
}
