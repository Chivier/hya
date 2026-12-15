//! Construct ordered, byte-exact source trees, including deliberately malformed manifests.
//! Use the calling test's BundleSource and SourceFile imports in both test crates.
macro_rules! bundle_source {
    ($name:expr, $($path:expr => $data:expr),+ $(,)?) => {
        BundleSource::new($name, vec![$(SourceFile::new($path, $data)),+])
    };
}

pub(crate) use bundle_source;
