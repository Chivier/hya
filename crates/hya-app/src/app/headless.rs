//! Headless run-to-completion of a bundle driver.

use std::future::Future;
use std::sync::Arc;

use tokio_util::sync::CancellationToken;

use crate::app::BuiltSessionEngine;
use crate::tool::host_runtime::{DriverReport, DriverRequest, HostError, NativeDriver};

pub fn prepare_driver<S: hya_session::store::application::RuntimeLifecycle>(
    built: &BuiltSessionEngine<S>,
    name: &str,
    request: DriverRequest,
    cancel: CancellationToken,
) -> anyhow::Result<impl Future<Output = Result<DriverReport, HostError>> + use<S>> {
    let bundle = name.split_once(':').map_or(name, |(b, _)| b);
    let driver: Arc<dyn NativeDriver> = built.driver(name).ok_or_else(|| {
        anyhow::anyhow!(
            "driver `{name}` is unavailable: its bundle `{bundle}` is not enabled \
             (running with `--bare`, or `{bundle}` is disabled under `bundles.builtin` in `config.toml`)"
        )
    })?;
    let engine = built.engine();
    Ok(async move {
        let lease = engine
            .admit_session_scope_work(request.session)
            .await
            .map_err(|e| HostError::Internal(e.to_string()))?;
        let run = driver.run(request, cancel.clone());
        tokio::pin!(run);
        tokio::select! {
            outcome = &mut run => outcome,
            () = lease.cancellation().cancelled() => {
                cancel.cancel();
                run.await
            }
        }
    })
}
