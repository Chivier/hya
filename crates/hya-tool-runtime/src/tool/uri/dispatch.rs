//! Dispatch registered and local schemes, including projections on read.
use super::{
    ArtifactId, DynamicUriCtx, DynamicUriHandler, HandleContent, HandleError, HandleRef,
    HandleRouter, HandleScheme, Projection, ResolvedHandle, SchemeRegistry, WriteHandleOutcome,
    read_uri_body,
};
use crate::tool::{path::open_regular_file, preview};
use hya_domain::domain::SessionId;
use serde_json::Value;
use std::{fs, io, path::PathBuf, sync::Arc};

impl HandleRouter {
    fn dyn_ctx(&self, session: Option<SessionId>) -> DynamicUriCtx<'_> {
        DynamicUriCtx {
            session,
            actor_claim: self.actor_claim,
            workdir: &self.workdir,
        }
    }
    fn lookup_dynamic<'a>(
        &'a self,
        uri: &'a str,
    ) -> Result<(&'a str, Option<&'a dyn DynamicUriHandler>), HandleError> {
        let (s, _) = uri
            .split_once("://")
            .ok_or_else(|| HandleError::NotAHandle(uri.into()))?;
        if SchemeRegistry::is_internal_scheme(s) {
            return Ok((s, None));
        }
        let h = self
            .dynamic_handlers
            .get(s)
            .map(Arc::as_ref)
            .ok_or_else(|| HandleError::UnknownScheme(s.into()))?;
        Ok((s, Some(h)))
    }
    pub async fn resolve_uri(
        &self,
        session: Option<SessionId>,
        uri: &str,
    ) -> Result<ResolvedHandle, HandleError> {
        let (s, h) = self.lookup_dynamic(uri)?;
        let Some(h) = h else {
            let r: HandleRef = uri.parse()?;
            let router = self.clone();
            let c = tokio::task::spawn_blocking(move || router.resolve(&r))
                .await
                .map_err(io::Error::other)??;
            return Ok(ResolvedHandle {
                body: c.body,
                scheme: c.scheme.as_str().into(),
                media_type: c.media_type,
                metadata: None,
                internal: Some(c.scheme),
            });
        };
        let c = h.read(self.dyn_ctx(session), uri).await?;
        Ok(ResolvedHandle {
            body: c.body,
            scheme: s.into(),
            media_type: c.media_type,
            metadata: c.metadata,
            internal: None,
        })
    }
    pub async fn write_uri(
        &self,
        session: Option<SessionId>,
        uri: &str,
        content: &str,
    ) -> Result<WriteHandleOutcome, HandleError> {
        let (s, h) = self.lookup_dynamic(uri)?;
        let Some(h) = h else {
            return Ok(WriteHandleOutcome::LocalPath(
                self.write_target(&uri.parse()?)?,
            ));
        };
        if !h.writable() {
            return Err(HandleError::SchemeNotWritable(s.into()));
        }
        Ok(WriteHandleOutcome::Handled(
            h.write(self.dyn_ctx(session), uri, content).await?,
        ))
    }
    pub fn resolve(&self, r: &HandleRef) -> Result<HandleContent, HandleError> {
        let (body, media_type) = match r.scheme() {
            HandleScheme::Artifact => {
                let (m, b) = self.artifacts.load(&ArtifactId::parse(r.path())?)?;
                (b, m.media_type)
            }
            HandleScheme::Skill => (
                self.skills
                    .body(&self.workdir, r.path())
                    .ok_or_else(|| HandleError::NotFound(r.to_string()))?,
                "text/markdown".into(),
            ),
            HandleScheme::Local => {
                let target = self.local_read_target(r)?;
                let file = open_regular_file(&target, &fs::metadata(&target)?, true)?;
                let body = read_uri_body(file, r, "local URI body")?;
                (
                    String::from_utf8(body)
                        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?,
                    "text/plain".into(),
                )
            }
        };
        Ok(HandleContent {
            body: apply_projection(&body, r.projection())?,
            scheme: r.scheme(),
            media_type,
        })
    }
    pub fn local_read_target(&self, r: &HandleRef) -> Result<PathBuf, HandleError> {
        self.check_local_root()?;
        let target = match self.local_root.join(r.path()).canonicalize() {
            Ok(path) => path,
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                return Err(HandleError::NotFound(format!("local://{}", r.path())));
            }
            Err(e) => return Err(e.into()),
        };
        if !target.starts_with(self.local_root.canonicalize()?) {
            return Err(HandleError::MalformedPath(r.path().into()));
        }
        Ok(target)
    }
    pub fn write_target(&self, r: &HandleRef) -> Result<PathBuf, HandleError> {
        if r.scheme() != HandleScheme::Local {
            return Err(HandleError::NotWritable(r.scheme()));
        }
        if r.projection() != &Projection::Whole {
            return Err(HandleError::MalformedQuery(r.to_string()));
        }
        self.check_local_root()?;
        std::fs::create_dir_all(&self.local_root)?;
        let (root, target) = (
            self.local_root.canonicalize()?,
            self.local_root.join(r.path()),
        );
        if target.is_symlink() {
            return Err(HandleError::MalformedPath(r.path().into()));
        }
        let anchor = target
            .ancestors()
            .skip(1)
            .find(|c| c.exists())
            .ok_or_else(|| HandleError::MalformedPath(r.path().into()))?;
        if !anchor.canonicalize()?.starts_with(&root) {
            return Err(HandleError::MalformedPath(r.path().into()));
        }
        Ok(target)
    }
    /// `.hya` and `.hya/local` must not be symlinks, or `local://` leaves the
    /// project. Checked before `create_dir_all`, which would follow them.
    fn check_local_root(&self) -> Result<(), HandleError> {
        for p in [self.workdir.join(".hya"), self.local_root.clone()] {
            if p.is_symlink() {
                return Err(HandleError::MalformedPath(p.display().to_string()));
            }
        }
        Ok(())
    }
}

fn apply_projection(body: &str, proj: &Projection) -> Result<String, HandleError> {
    let join = |it: &mut dyn Iterator<Item = &str>| {
        it.fold(String::new(), |mut o, l| {
            o.push_str(l);
            o.push('\n');
            o
        })
    };
    match proj {
        Projection::Whole => Ok(body.into()),
        Projection::Lines { start, end } => {
            let sk = start.saturating_sub(1);
            Ok(join(
                &mut body
                    .lines()
                    .skip(sk)
                    .take(end.map_or(usize::MAX, |e| e.saturating_sub(sk))),
            ))
        }
        Projection::Head { lines } => Ok(join(&mut body.lines().take(*lines))),
        Projection::Tail { lines } => Ok(join(
            &mut body
                .lines()
                .skip(body.lines().count().saturating_sub(*lines)),
        )),
        Projection::Search { query } => Ok(preview::search(body, query)),
        Projection::Grep { pattern } => {
            let re = regex::Regex::new(pattern)
                .map_err(|e| HandleError::MalformedQuery(format!("grep={pattern}: {e}")))?;
            Ok(join(&mut body.lines().filter(|l| re.is_match(l))))
        }
        Projection::Query { path } => {
            let value: Value = serde_json::from_slice(body.as_bytes()).map_err(|e| {
                HandleError::MalformedQuery(format!("q={path}: body is not JSON: {e}"))
            })?;
            let mut cur = &value;
            for seg in path.split('.').filter(|s| !s.is_empty()) {
                cur = match cur {
                    Value::Object(m) => m
                        .get(seg)
                        .ok_or_else(|| HandleError::NotFound(format!("q={path}")))?,
                    Value::Array(a) => a
                        .get(
                            seg.parse::<usize>()
                                .map_err(|_| HandleError::MalformedQuery(format!("q={path}")))?,
                        )
                        .ok_or_else(|| HandleError::NotFound(format!("q={path}")))?,
                    _ => return Err(HandleError::NotFound(format!("q={path}"))),
                };
            }
            Ok(match cur {
                Value::String(s) => s.clone(),
                o => serde_json::to_string_pretty(o).unwrap_or_else(|_| o.to_string()),
            })
        }
    }
}
