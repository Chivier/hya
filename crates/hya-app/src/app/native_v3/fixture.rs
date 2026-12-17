//! Real peer fixtures for generation attachment and lazy hook delivery.
use super::*;

pub(in crate::app) fn load(
    bundle: &Bundle,
    host: &Arc<AppHostRuntime>,
) -> anyhow::Result<(Arc<LoadedV3>, Registrations, Vec<Arc<Service>>)> {
    let generation = Arc::new(Negotiated::load(&bundle.clone().into(), false)?);
    let (neg, regs, svcs) = attach_generation(bundle, host, false, generation, false)?;
    Ok((
        neg.loaded
            .get_or_load_sync()
            .map_err(|e| anyhow::anyhow!("{e}"))?,
        regs,
        svcs,
    ))
}

pub(in crate::app) fn send_observation(loaded: Arc<LazyLoaded>) {
    let sink = hooks::observe::ObservationSink::lazy(loaded, "hooks".into());
    sink.send(1, 1, "event", None, &serde_json::json!({}));
}

pub(in crate::app) fn attach_without_services(
    bundle: &Bundle,
    host: &Arc<AppHostRuntime>,
    generation: Arc<Negotiated>,
) -> anyhow::Result<()> {
    attach_generation(bundle, host, false, generation, true).map(|_| ())
}

#[allow(clippy::unwrap_used)]
#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn post_write_normalizer_reply_after_the_deadline_is_kept() {
    use crate::tool::post_write::PostWriteNormalizer;
    use std::time::Duration;
    let bundle = &crate::app::native_test_support::provider_catalog().bundles()[0];
    let generation = Negotiated::load(&bundle.clone().into(), false).unwrap();
    let loaded = generation.loaded.get_or_load_sync().unwrap();
    let normalizer = rewrite::Normalizer {
        peer: PeerSource::Eager(&loaded).peer(),
        handle: 4,
    };
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("late.txt");
    std::fs::write(&file, "raw").unwrap();
    let _deadline = crate::tool::deadline::install_scoped(Duration::from_millis(200));
    let out = normalizer.normalize(dir.path(), &file).await;
    loaded.shutdown().await;
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "normalized");
    assert!(out.modified);
    assert_eq!(
        out.warnings,
        [
            "late formatter",
            "post-write normalizer exceeded its deadline"
        ]
    );
}
