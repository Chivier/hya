//! A relay room can serve an application protocol without Hya's HTTP or gRPC server.
mod profiles;

use std::{sync::Arc, time::Duration};

use futures::future::BoxFuture;
use hya_relay_host::relay_host::{
    RelayHost, RelaySettings, RelayState, StreamService, TunnelIo, remote::Principal,
};
use hya_relay_net::relay_net::{
    client::{ClientConfig, RelayClient},
    server::{RelayServer, RelayServerConfig},
    tunnel::{NoiseStream, TunnelConfig},
};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio_util::sync::CancellationToken;

struct Echo;

impl StreamService for Echo {
    fn serve(
        self: Arc<Self>,
        mut io: Box<dyn TunnelIo>,
        principal: Option<Principal>,
        graceful: CancellationToken,
        (revoked, _): (CancellationToken, Duration),
    ) -> BoxFuture<'static, ()> {
        Box::pin(async move {
            // This room accepts only legacy clients, with no device grant.
            if principal.is_some() {
                return;
            }
            let mut buf = [0; 4];
            tokio::select! {
                () = graceful.cancelled() => {},
                () = revoked.cancelled() => {},
                result = io.read_exact(&mut buf) => {
                    if result.is_ok() {
                        let _ = io.write_all(&buf).await;
                        let _ = io.flush().await;
                        let _ = io.shutdown().await;
                    }
                }
            }
        })
    }
}

#[tokio::test]
async fn custom_stream_service_can_be_released_independently() -> anyhow::Result<()> {
    let stop = CancellationToken::new();
    let cfg =
        RelayServerConfig::new("127.0.0.1:0".parse()?).drain_timeout(Duration::from_millis(100));
    let (addr, serve) = RelayServer::bind(cfg, stop.clone().cancelled_owned()).await?;
    let proxy = tokio::spawn(serve);
    let host = RelayHost::default();
    let service: Arc<dyn StreamService> = Arc::new(Echo);
    let weak = Arc::downgrade(&service);
    host.set_service(weak.clone());
    let result = tokio::time::timeout(Duration::from_secs(15), async {
        let mut settings = RelaySettings::new(format!("http://{addr}"));
        settings.ephemeral = true;
        let link = host.connect(settings).await?;
        while host.status().state != RelayState::Connected {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        let client = RelayClient::from_link(&link, ClientConfig::default())?;
        let leg = client.open(link.room_id()).await?;
        let mut io = NoiseStream::initiate_link(leg, &link, TunnelConfig::default()).await?;
        io.write_all(b"ping").await?;
        io.flush().await?;
        let mut received = [0; 4];
        io.read_exact(&mut received).await?;
        assert_eq!(&received, b"ping");
        drop(io);
        drop(service);
        while weak.upgrade().is_some() {
            tokio::task::yield_now().await;
        }
        assert_eq!(host.status().state, RelayState::Connected);
        anyhow::Ok(())
    })
    .await;
    host.shutdown().await;
    stop.cancel();
    proxy.await?;
    result?
}

#[tokio::test]
async fn invalid_control_request_never_starts_a_room() {
    use hya_api::v2 as pb;
    use hya_relay_host::relay_host::RelayHostError;

    let host = RelayHost::default();
    let control = host.control();
    assert!(matches!(
        control.link(),
        Err(RelayHostError::FailedPrecondition(_))
    ));
    for request in [
        pb::ConnectRelayRequest::default(),
        pb::ConnectRelayRequest {
            proxy_url: "http://127.0.0.1".into(),
            transport: "unknown".into(),
            ..Default::default()
        },
        pb::ConnectRelayRequest {
            proxy_url: "http://127.0.0.1".into(),
            extra_ca_path: "relative.pem".into(),
            ..Default::default()
        },
    ] {
        assert!(matches!(
            control.connect(request).await,
            Err(RelayHostError::InvalidArgument(_))
        ));
        assert_eq!(host.status().state, RelayState::Disconnected);
    }
    let status = control.disconnect().await;
    assert_eq!(status.state(), pb::RelayState::Disconnected);
    assert!(status.redacted_link.is_empty());
    host.shutdown().await;
}
