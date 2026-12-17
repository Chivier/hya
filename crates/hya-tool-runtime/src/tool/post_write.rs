use std::{fmt, path::Path, sync::Arc};

use futures::future::BoxFuture;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PostWriteOutcome {
    pub modified: bool,
    pub warnings: Vec<String>,
}
#[derive(Clone, Default)]
pub struct PostWritePlane {
    normalizers: Arc<[Arc<dyn PostWriteNormalizer>]>,
}

pub trait PostWriteNormalizer: Send + Sync {
    fn normalize<'a>(&'a self, wd: &'a Path, p: &'a Path) -> BoxFuture<'a, PostWriteOutcome>;
}

impl fmt::Debug for PostWritePlane {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PostWritePlane")
            .field("count", &self.normalizers.len())
            .finish()
    }
}

impl PostWritePlane {
    pub fn new(normalizers: Vec<Arc<dyn PostWriteNormalizer>>) -> Self {
        Self {
            normalizers: normalizers.into(),
        }
    }
    getters! { pub fn is_empty -> bool: |s| s.normalizers.is_empty(); }
    pub async fn normalize(&self, wd: &Path, path: &Path) -> PostWriteOutcome {
        let mut out = PostWriteOutcome::default();
        for n in self.normalizers.iter() {
            let s = n.normalize(wd, path).await;
            out.modified |= s.modified;
            out.warnings.extend(s.warnings);
        }
        out
    }
}
