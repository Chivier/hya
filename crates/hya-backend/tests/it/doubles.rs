//! Static metadata shared by test doubles. Keep execution, gates and model
//! selection in each test so their behavior is visible at the point of use.

macro_rules! hook {
    ($id:literal, $($point:ident),+ $(,)?) => {
        fn id(&self) -> &str {
            $id
        }
        fn hook_points(&self) -> &[hya_backend::engine::HookPoint] {
            &[$(hya_backend::engine::HookPoint::$point),+]
        }
    };
}

macro_rules! object_tool {
    ($name:literal, $description:literal $(,)?) => {
        fn name(&self) -> &str {
            $name
        }
        fn schema(&self) -> hya_native_v3_wire::domain::ToolSchema {
            $crate::fixtures::object_tool(self.name(), $description)
        }
    };
}

macro_rules! provider {
    ($id:literal, $($key:ident: $value:literal),+ $(,)?) => {
        $crate::doubles::provider!($id, hya_backend::provider::Capabilities {
            $($key: $value,)+
            ..Default::default()
        });
    };
    ($id:literal, $caps:expr $(,)?) => {
        fn id(&self) -> &str {
            $id
        }
        fn capabilities(&self, _: &hya_native_v3_wire::domain::ModelRef) -> Option<hya_backend::provider::Capabilities> {
            Some($caps)
        }
    };
}

pub(crate) use {hook, object_tool, provider};
