//! Long-lived native service managing LSP servers and
//! code formatters for `hya/coding-extras`.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, RwLock};

use hya_bundle_native_v3::{bundle_config, error};
use hya_bus::conversion::json as attach_json;
use hya_bus::dispatch::bundle::service;
use hya_bus::status::STATUS_INVALID_ARGUMENT;
use hya_bus::wire::{self as w, bundle as b};
use hya_bus::{AttachmentData, CallContext, CallError, Packet};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::formatter::config::RawFormatterConfig;
use crate::formatter::{BuiltinFormatterProvider, FormatterPlane};
use crate::lsp_service::{self, LspPlane, ProcessLspProvider};

/// Bundle identity owning the coding-extras service and hooks.
pub const BUNDLE_ID: &str = "hya/coding-extras";

/// Stable service ID for the LSP and formatter background service.
pub const SERVICE_ID: &str = "lsp-formatter";

/// Parsed `config.yml` shape for `hya/coding-extras`.
#[derive(Clone, Debug, Default, Deserialize)]
pub struct CodingExtrasConfig {
    /// Formatter configuration (`false`, `true`, or named override map).
    #[serde(default)]
    pub formatter: RawFormatterConfig,
    /// LSP configuration (`false`, `true`, or named server map).
    #[serde(default)]
    pub lsp: Option<lsp_service::config::Selection>,
}

/// Shared runtime state holding the active [`FormatterPlane`] and [`LspPlane`]
/// configured by the native service.
#[derive(Default)]
pub struct CodingExtrasState {
    formatter: RwLock<FormatterPlane>,
    lsp: RwLock<LspPlane>,
    lsp_provider: RwLock<Option<Arc<ProcessLspProvider>>>,
    started: AtomicBool,
}

impl CodingExtrasState {
    /// Create an empty, unstarted state container.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Create a pre-populated state container (for testing or direct embedding).
    #[must_use]
    pub fn with_planes(formatter: FormatterPlane, lsp: LspPlane) -> Self {
        Self {
            formatter: RwLock::new(formatter),
            lsp: RwLock::new(lsp),
            lsp_provider: RwLock::new(None),
            started: AtomicBool::new(true),
        }
    }

    /// Current active formatter plane.
    #[must_use]
    pub fn formatter(&self) -> FormatterPlane {
        self.formatter
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    /// Current active LSP plane.
    #[must_use]
    pub fn lsp(&self) -> LspPlane {
        self.lsp
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    /// Whether the service start has succeeded and not yet stopped.
    #[must_use]
    pub fn is_started(&self) -> bool {
        self.started.load(Ordering::Acquire)
    }

    /// Configure formatter and LSP planes from a decoded bundle configuration JSON value.
    ///
    /// # Errors
    /// Returns an invalid-argument error if the configuration cannot be parsed
    /// or declares an invalid LSP server entry.
    pub fn configure_from_value(&self, value: &Value) -> Result<(), CallError> {
        let config: CodingExtrasConfig = if value.is_null() {
            CodingExtrasConfig::default()
        } else {
            serde_json::from_value(value.clone()).map_err(|err| {
                error(
                    STATUS_INVALID_ARGUMENT,
                    format!("invalid {BUNDLE_ID} bundle config: {err}"),
                )
            })?
        };
        let formatter_plane = FormatterPlane::new(Arc::new(BuiltinFormatterProvider::new(
            config.formatter.into(),
        )));
        let (lsp_plane, lsp_provider) = lsp_service::from_selection(config.lsp)
            .map_err(|err| error(STATUS_INVALID_ARGUMENT, err))?;

        *self
            .formatter
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = formatter_plane;
        *self
            .lsp
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = lsp_plane;
        *self
            .lsp_provider
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = lsp_provider;
        self.started.store(true, Ordering::Release);
        Ok(())
    }

    /// Shut down any running LSP server subprocesses and reset planes.
    pub async fn shutdown(&self) {
        self.started.store(false, Ordering::Release);
        let provider = self
            .lsp_provider
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        *self
            .lsp
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = LspPlane::default();
        *self
            .formatter
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = FormatterPlane::default();
        if let Some(provider) = provider {
            provider.shutdown_all().await;
        }
    }
}

impl service::Handler<CallContext<'_>, AttachmentData> for crate::CodingExtras {
    async fn start(
        &self,
        context: &CallContext<'_>,
        _: Packet<b::ExportRef, AttachmentData>,
    ) -> Result<Packet<w::Empty, AttachmentData>, CallError> {
        let config = bundle_config(context, BUNDLE_ID).await?;
        self.state.configure_from_value(&config)?;
        Ok(Packet::default())
    }

    async fn stop(
        &self,
        _: &CallContext<'_>,
        _: Packet<b::StopRequest, AttachmentData>,
    ) -> Result<Packet<w::Empty, AttachmentData>, CallError> {
        self.state.shutdown().await;
        Ok(Packet::default())
    }

    async fn health(
        &self,
        _: &CallContext<'_>,
        _: Packet<b::ExportRef, AttachmentData>,
    ) -> Result<Packet<b::HealthResponse, AttachmentData>, CallError> {
        let healthy = self.state.is_started();
        let mut reply = Packet::new(b::HealthResponse {
            healthy,
            status: if healthy { "ready" } else { "stopped" }.into(),
            details: None,
        });
        if healthy {
            reply.message.details = Some(attach_json(
                &mut reply,
                &json!({
                    "lsp_configured": self.state.lsp().is_configured(),
                    "formatter_configured": self.state.formatter().is_configured(),
                }),
            )?);
        }
        Ok(reply)
    }
}
