//! Real-binary round-trip for `hya session archive|unarchive|list` on direct DBs.
//! Live-server routed archive/unarchive is covered in `db_writers.rs`.

use hya_backend::store::SessionStore;
use hya_native_v3_wire::domain::SessionId;

use crate::common::{Scratch, TestResult, assert_success};

async fn seed(
    db: &std::path::Path,
    parent: Option<SessionId>,
) -> Result<SessionId, Box<dyn std::error::Error>> {
    let store = SessionStore::connect(&db.to_string_lossy()).await?;
    let session = SessionId::new();
    store
        .append_event(
            session,
            &crate::events::project_session(session, parent, "hya-main", "fake", "/tmp"),
        )
        .await?;
    Ok(session)
}

#[tokio::test]
async fn sessions_archive_and_unarchive_round_trip_and_reject_child_or_unknown() -> TestResult {
    let scratch = Scratch::new("hya-sessions-archive")?;
    std::fs::create_dir_all(scratch.0.join("state"))?;
    let db = scratch.db();
    let kept = seed(&db, None).await?.to_string();
    let parked = seed(&db, None).await?;
    let child = seed(&db, Some(parked)).await?.to_string();
    let parked = parked.to_string();

    let run = |args: &[&str]| {
        scratch
            .hya()
            .arg("session")
            .args(args)
            .arg("--db")
            .arg(&db)
            .output()
    };

    let out = run(&["archive", &parked])?;
    assert_success("archive", &out);
    assert!(String::from_utf8(out.stdout)?.contains(&format!("archived {parked}")));

    let active = String::from_utf8(run(&["list"])?.stdout)?;
    assert!(
        active.contains(&kept) && !active.contains(&parked),
        "{active}"
    );
    assert!(String::from_utf8(run(&["list", "--archived"])?.stdout)?.contains(&parked));
    let all = String::from_utf8(run(&["list", "--all"])?.stdout)?;
    assert!(all.contains(&parked) && all.contains(&kept) && all.contains(&child));

    assert!(!run(&["archive", &child])?.status.success());
    assert!(
        !run(&["archive", &SessionId::new().to_string()])?
            .status
            .success()
    );

    let out = run(&["unarchive", &parked])?;
    assert_success("unarchive", &out);
    assert!(String::from_utf8(run(&["list"])?.stdout)?.contains(&parked));
    Ok(())
}

#[tokio::test]
async fn session_list_all_profiles_reads_every_profile_database_read_only() -> TestResult {
    let scratch = Scratch::new("hya-sessions-all-profiles")?;
    let (state, profiles) = (
        scratch.0.join("state/hya"),
        scratch.0.join("config/hya/profiles"),
    );
    std::fs::create_dir_all(state.join("profiles/review"))?;
    std::fs::create_dir_all(&profiles)?;
    for p in ["review", "empty", "default"] {
        std::fs::write(profiles.join(format!("{p}.toml")), "")?;
    }
    let main = seed(&state.join("sessions.db"), None).await?.to_string();
    let review = seed(&state.join("profiles/review/sessions.db"), None)
        .await?
        .to_string();
    let list = |extra: &[&str]| {
        scratch
            .hya()
            .args(["session", "list", "--all-profiles"])
            .args(extra)
            .output()
    };

    let out = list(&[])?;
    assert_success("list", &out);
    let text = String::from_utf8(out.stdout)?;
    assert!(
        text.contains(&format!("default  {main}  events=1"))
            && text.contains(&format!("review  {review}  events=1"))
            && text.lines().count() == 2,
        "{text}"
    );
    let out = list(&["--json"])?;
    assert_success("list json", &out);
    let rows: serde_json::Value = serde_json::from_slice(&out.stdout)?;
    let mut got: Vec<_> = rows
        .as_array()
        .ok_or("array")?
        .iter()
        .map(|r| (r["profile"].clone(), r["id"].clone()))
        .collect();
    got.sort_by_key(|(p, _)| p.to_string());
    assert_eq!(
        got,
        [
            (serde_json::json!("default"), serde_json::json!(main)),
            (serde_json::json!("review"), serde_json::json!(review)),
        ]
    );
    assert!(!state.join("profiles/empty").exists());
    assert!(!state.join("sessions.db.runtime-owner.lock").exists());
    assert!(!list(&["--db", "x.db"])?.status.success());
    Ok(())
}
