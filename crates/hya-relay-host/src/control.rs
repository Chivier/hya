//! Local control of a relay host through the v2 messages. The transport
//! must check local ownership before exposing these methods to a caller.
use crate::relay_host::{RelayHost, RelayHostError, RelaySettings, RelayState, RelayStatus};
use hya_api::{protobuf::Timestamp, v2 as pb};
use std::{path::PathBuf, time::UNIX_EPOCH};

pub struct RelayControl<'a>(&'a RelayHost);

impl RelayHost {
    pub fn control(&self) -> RelayControl<'_> {
        RelayControl(self)
    }
}

impl RelayControl<'_> {
    pub async fn connect(
        &self,
        req: pb::ConnectRelayRequest,
    ) -> Result<pb::ConnectRelayResponse, RelayHostError> {
        let url = req.proxy_url.trim();
        if url.is_empty() {
            return Err(RelayHostError::InvalidArgument(
                "proxy_url is required".into(),
            ));
        }
        let mut settings = RelaySettings::new(url.to_owned());
        let transport = req.transport.trim();
        if !transport.is_empty() {
            settings.transport = transport.parse().map_err(|_| {
                RelayHostError::InvalidArgument(format!("unknown relay transport `{transport}`"))
            })?;
        }
        let ca = req.extra_ca_path.trim();
        if !ca.is_empty() {
            let path = PathBuf::from(ca);
            if !path.is_absolute() {
                return Err(RelayHostError::InvalidArgument(
                    "the relay CA path must be absolute".into(),
                ));
            }
            settings.extra_ca = Some(path);
        }
        settings.ephemeral = req.ephemeral;
        let link = self.0.connect(settings).await?;
        Ok(pb::ConnectRelayResponse {
            status: Some(self.0.status().into()),
            link: link.to_secret_string(),
        })
    }

    pub async fn disconnect(&self) -> pb::RelayStatus {
        self.0.disconnect().await;
        self.0.status().into()
    }

    pub fn link(&self) -> Result<pb::RelayLinkResponse, RelayHostError> {
        let link = self.0.link().ok_or_else(|| {
            RelayHostError::FailedPrecondition(
                "not connected to a relay (hya relay connect <url>)".into(),
            )
        })?;
        Ok(pb::RelayLinkResponse {
            link: link.to_secret_string(),
            status: Some(self.0.status().into()),
        })
    }

    pub async fn rotate(&self) -> Result<pb::RelayLinkResponse, RelayHostError> {
        let link = self.0.rotate().await?;
        Ok(pb::RelayLinkResponse {
            link: link.map(|l| l.to_secret_string()).unwrap_or_default(),
            status: Some(self.0.status().into()),
        })
    }

    /// Discard the old link when revoking every paired device.
    pub async fn revoke_link(&self) -> Result<(), RelayHostError> {
        if self.0.status().state != RelayState::Disconnected {
            self.0.rotate().await?;
            self.0.disconnect().await;
        }
        Ok(())
    }
}

impl From<RelayStatus> for pb::RelayStatus {
    fn from(s: RelayStatus) -> Self {
        use {RelayState as R, pb::RelayState as P};
        let since = s.connected_since.and_then(|t| {
            t.duration_since(UNIX_EPOCH)
                .ok()
                .and_then(|d| i64::try_from(d.as_millis()).ok())
                .map(Timestamp::from_millis)
        });
        pb::RelayStatus {
            state: (match s.state {
                R::Disconnected => P::Disconnected,
                R::Connecting => P::Connecting,
                R::Connected => P::Connected,
                R::Backoff => P::Backoff,
            }) as i32,
            proxy: s.proxy.unwrap_or_default(),
            room_id: s.room_id.unwrap_or_default(),
            redacted_link: s.redacted_link.unwrap_or_default(),
            transport: s.transport.map(|t| t.as_str().into()).unwrap_or_default(),
            binding: s
                .binding
                .as_ref()
                .map(|b| b.binding.as_str().into())
                .unwrap_or_default(),
            binding_reason: s
                .binding
                .as_ref()
                .map(|b| b.reason.to_string())
                .unwrap_or_default(),
            last_error: s.last_error.unwrap_or_default(),
            connected_since: since,
            active_streams: u32::try_from(s.active_streams).unwrap_or(u32::MAX),
            ephemeral: s.ephemeral,
        }
    }
}
