//! Construct ordered, byte-exact source trees, including deliberately malformed manifests.
//! Use the calling test's BundleSource and SourceFile imports in both test crates.
macro_rules! bundle_source {
    ($name:expr, $($path:expr => $data:expr),+ $(,)?) => {
        BundleSource::new($name, vec![$(SourceFile::new($path, $data)),+])
    };
}

// Match both the error variant and every required fragment of its detail.
macro_rules! assert_invalid_manifest {
    ($result:expr, $($fragment:expr),+ $(,)?) => {
        assert!(matches!(
            $result,
            Err(BundleError::InvalidManifest { detail, .. }) if $(detail.contains($fragment))&&+
        ))
    };
}

pub(crate) use {assert_invalid_manifest, bundle_source};
