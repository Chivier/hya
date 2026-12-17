pub use hya_plugin_wire::PluginError;

crate::plugin::child_io::impl_rpc_error!(
    PluginError,
    FrameError::OversizedLine { limit, .. } => Self::OversizedLine(limit),
    Self::OversizedLine,
    |code, message, data| Self::Rpc {
        code,
        message,
        data
    }
);
