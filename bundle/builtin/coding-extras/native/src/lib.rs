//! Native ABI v3 entry point for `hya/coding-extras`.

use hya_coding_extras_core::CodingExtras;

hya_bus::export_native_bundle_v3!(CodingExtras, id = "hya/coding-extras", version = "0.2.10");
