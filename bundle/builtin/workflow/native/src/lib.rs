//! Native ABI v3 entry point for `hya/workflow`.

pub use hya_workflow_core::*;

hya_bus::export_native_bundle_v3!(Workflow, id = "hya/workflow", version = "0.2.8");
