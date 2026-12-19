//! Hashline behavior exercised with scoped SDK calls and a TestHost.

#![allow(clippy::unwrap_used)]

mod common;
mod edit_hashline;
mod grep;
mod read_write;

use std::path::Path;
use std::sync::Arc;

use hya_bundle_native_v3::path::{display_path, resolve_file};
use hya_bundle_native_v3::testing::TestToolContext;
use hya_bus::dispatch::host::tool_host;
use hya_bus::wire::host as h;
use hya_bus::{Action, Packet, Resource, ToolError};
use serde_json::Value;

use crate::{EDIT, GREP, HashlineTools, READ, WRITE, assert_external_directory};

fn hashline_registry() -> Registry {
    Registry(Arc::new(HashlineTools::new()))
}

struct Registry(Arc<HashlineTools>);

struct Tool {
    tools: Arc<HashlineTools>,
    handle: u64,
}

impl Registry {
    fn get(&self, name: &str) -> Option<Arc<Tool>> {
        let handle = match name {
            "read" => READ,
            "write" => WRITE,
            "edit" => EDIT,
            "grep" => GREP,
            _ => return None,
        };
        Some(Arc::new(Tool {
            tools: Arc::clone(&self.0),
            handle,
        }))
    }
}

impl Tool {
    fn schema(&self) -> hya_bus::ToolSchema {
        match self.handle {
            READ => self.tools.read.schema(),
            WRITE => self.tools.write.schema(),
            EDIT => self.tools.edit.schema(),
            GREP => self.tools.grep.schema(),
            _ => unreachable!(),
        }
    }

    async fn execute(&self, test: &TestToolContext, input: Value) -> Result<Value, ToolError> {
        // Keep RPC scripts scoped to this call when a fixture runs concurrent invocations.
        let host = test.host.context();
        let context = test.bind(&host);
        match self.handle {
            READ => self.tools.read.execute(&context, input).await,
            WRITE => self.tools.write.execute(&context, input).await,
            EDIT => self.tools.edit.execute(&context, input).await,
            GREP => self.tools.grep.execute(&context, input).await,
            _ => unreachable!(),
        }
    }
}

pub(super) async fn script_reservation(
    ctx: &hya_bundle_native_v3::ToolContext<'_, '_>,
    path: &Path,
) -> Result<(), ToolError> {
    if let Some(test) = TestToolContext::from_context(ctx) {
        let path = resolve_file(&ctx.workdir, &display_path(path));
        assert_external_directory(ctx, &path, false).await?;
        ctx.permission(Action::Edit, Resource::Path(display_path(&path)))
            .await?;
        test.host
            .script(
                tool_host::APPLY_EFFECTS,
                Ok(Packet::new(h::ApplyEffectsResponse {
                    completions: vec![h::EffectCompletion {
                        effect_id: 1,
                        outcome: Some(h::effect_completion::Outcome::Reservation(
                            h::FileReservation {
                                token: 1,
                                paths: vec![path.as_os_str().as_encoded_bytes().to_vec()],
                            },
                        )),
                    }],
                })),
            )
            .map_err(|err| ToolError::Other(err.to_string()))?;
    }
    Ok(())
}

pub(super) fn script_normalizer(
    ctx: &hya_bundle_native_v3::ToolContext<'_, '_>,
) -> Result<(), ToolError> {
    if let Some(test) = TestToolContext::from_context(ctx) {
        test.host
            .script(
                tool_host::APPLY_EFFECTS,
                Err(hya_bus::status::STATUS_UNAVAILABLE.into()),
            )
            .map_err(|err| ToolError::Other(err.to_string()))?;
    }
    Ok(())
}
