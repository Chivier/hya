#![allow(clippy::unwrap_used)]

#[test]
fn install_confirmation_and_preview_formatting() {
    assert_eq!(super::format_schema_rows(&[]), "SCHEME TOOL WRITABLE\n");
    assert_eq!(
        super::format_schema_rows(&[crate::bundle::PreparedSchema {
            scheme: "db".into(),
            tool: "query".into(),
            writable: false,
        }]),
        "SCHEME TOOL WRITABLE\ndb query false\n"
    );
    let mut out = Vec::new();
    super::confirm_from(
        "Install x\n",
        "install",
        true,
        std::io::Cursor::new(""),
        &mut out,
    )
    .unwrap();
    assert!(out.is_empty());
    super::confirm_from(
        "Install x\n",
        "install",
        false,
        std::io::Cursor::new("YES\n"),
        &mut out,
    )
    .unwrap();
    assert!(String::from_utf8(out).unwrap().contains("[y/N]"));
    for input in ["n\n", ""] {
        let err = super::confirm_from(
            "Remove x\n",
            "remove",
            false,
            std::io::Cursor::new(input),
            &mut Vec::new(),
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("cancelled"), "{input:?}: {err}");
    }
    assert_eq!(
        super::action_label(&crate::app::bundle_registry::BundleInstallAction::Replace {
            installed_version: "1.0.0".into()
        }),
        "replace from=1.0.0"
    );
}
