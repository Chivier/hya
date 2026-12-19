//! Coding-extras behavior exercised with the in-memory SDK host.

#![allow(clippy::unwrap_used)]

mod ask_user;
mod common;
mod formatter;
mod fs_tools;
mod patch_hooks;

use std::sync::Arc;

use hya_bundle_native_v3::testing::TestToolContext;
use hya_bus::ToolError;
use serde_json::Value;

use crate::formatter::FormatterPlane;
use crate::lsp_service::LspPlane;
use crate::{
    ASK, CodingExtrasState, CodingTools, FIND, GLOB, LS, LSP, PATCH, apply_patch,
    ask_user::AskUserTool,
    fs_tools::{FindTool, GlobTool, LsTool},
    lsp_tool,
};

fn coding_extras_registry() -> Registry {
    registry_with_planes(FormatterPlane::default(), LspPlane::default())
}

fn registry_with_planes(formatter: FormatterPlane, lsp: LspPlane) -> Registry {
    let state = Arc::new(CodingExtrasState::with_planes(formatter, lsp));
    Registry(Arc::new(CodingTools {
        patch: apply_patch::ApplyPatchTool::new(Arc::clone(&state)),
        lsp: lsp_tool::LspTool::new(state),
    }))
}

struct Registry(Arc<CodingTools>);

struct Tool {
    tools: Arc<CodingTools>,
    handle: u64,
}

impl Registry {
    fn get(&self, name: &str) -> Option<Tool> {
        let handle = match name {
            "ls" => LS,
            "glob" => GLOB,
            "find" => FIND,
            "apply_patch" => PATCH,
            "ask_user" => ASK,
            "lsp" => LSP,
            _ => return None,
        };
        Some(Tool {
            tools: Arc::clone(&self.0),
            handle,
        })
    }
}

impl Tool {
    fn schema(&self) -> hya_bus::ToolSchema {
        match self.handle {
            LS => LsTool.schema(),
            GLOB => GlobTool.schema(),
            FIND => FindTool.schema(),
            PATCH => self.tools.patch.schema(),
            ASK => AskUserTool.schema(),
            LSP => self.tools.lsp.schema(),
            _ => unreachable!(),
        }
    }

    async fn execute(&self, test: &TestToolContext, input: Value) -> Result<Value, ToolError> {
        let host = test.host.context();
        let context = test.bind(&host);
        match self.handle {
            LS => LsTool.execute(&context, input).await,
            GLOB => GlobTool.execute(&context, input).await,
            FIND => FindTool.execute(&context, input).await,
            PATCH => self.tools.patch.execute(&context, input).await,
            ASK => AskUserTool.execute(&context, input).await,
            LSP => self.tools.lsp.execute(&context, input).await,
            _ => unreachable!(),
        }
    }
}
