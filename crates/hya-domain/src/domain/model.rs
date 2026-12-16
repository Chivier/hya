//! Model/agent/tool string newtypes + the canonical tool schema.

use serde::{Deserialize, Serialize};

macro_rules! str_newtype {
    ($name:ident, $doc:expr) => {
        #[doc = $doc]
        #[derive(
            Clone, Debug, Default, Eq, PartialEq, Ord, PartialOrd, Hash, Serialize, Deserialize,
        )]
        #[serde(transparent)]
        pub struct $name(
            /// Underlying string value.
            pub String,
        );
        impl $name {
            /// Wrap an owned or borrowed string.
            #[must_use]
            pub fn new(s: impl Into<String>) -> Self {
                Self(s.into())
            }
            /// Borrow the underlying string.
            #[must_use]
            pub fn as_str(&self) -> &str {
                &self.0
            }
        }
        impl std::fmt::Display for $name {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str(&self.0)
            }
        }
        impl From<&str> for $name {
            fn from(s: &str) -> Self {
                Self(s.to_string())
            }
        }
        impl From<String> for $name {
            fn from(s: String) -> Self {
                Self(s)
            }
        }
    };
}

str_newtype!(AgentName, "Catalog or runtime agent name.");
str_newtype!(ModelRef, "Provider/model reference.");
str_newtype!(ToolName, "Canonical tool name.");

pub_struct! {
    #[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
    ToolSchema {
        name: ToolName, description: String, input_schema: serde_json::Value,
        #[serde(default, skip_serializing_if = "Option::is_none")] output_schema: Option<serde_json::Value>,
    };
}
