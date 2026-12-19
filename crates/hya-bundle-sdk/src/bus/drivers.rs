//! Stateless transforms run synchronously. Neither mutable generation state
//! nor a CallContext crosses the host task boundary.
use crate::dispatch::host::capability_directory as directory;
use crate::driver_route::{BinaryBegin, BinaryFinish, JsonBegin, JsonFinish, Route};
use crate::wire::CapabilitySpec as Spec;
use crate::{
    BundleAuthor, DENIED, Generation, INVALID, NOT_FOUND, PRECOND, Res, Router, UNIMPL,
    dispatch::bundle::driver, ffi, lock, ok, rt,
};

impl<B> Router<B> {
    /// Opt one exported Driver into a binary operation in addition to Run.
    /// Declare the directory requirement and keep the ordinary Driver route.
    ///
    /// Both functions must be bounded, synchronous and free of side effects.
    /// They run on host tasks and may overlap. Borrow unchanged bytes with
    /// `Ok(input.into())` or return an owned buffer when transforming data.
    /// The host authorizes and invokes the exact contract once. On failure
    /// or cancellation the finish transform may never run.
    ///
    /// # Panics
    /// Invalid or duplicate static registration fails generation startup.
    pub fn binary_driver(
        &mut self,
        handle: u64,
        exact: Spec,
        preferred_provider: Option<String>,
        begin: BinaryBegin,
        finish: BinaryFinish,
    ) {
        Route::register(
            &mut self.1.binary,
            handle,
            exact,
            preferred_provider,
            begin,
            finish,
        );
    }

    /// Opt in to a single exact call for a subset of ordinary Driver arguments.
    ///
    /// Keep the Driver handler and declare the directory requirement. Older hosts,
    /// ungranted generations and inputs declined by `begin` use ordinary Run.
    /// Return `None` before dispatch for inputs requiring discovery, another
    /// provider, context, side effects, stderr or a nonzero exit code.
    ///
    /// Accepted inputs must be equivalent to the handler's one call and successful
    /// exit with the returned stdout. The host still authorizes each invocation.
    /// `finish` receives the provider and reply bytes or the directory error code.
    /// An accepted input is never retried through Run, even if a transform fails.
    /// Both transforms must be bounded, synchronous and pure. They may overlap
    /// and cancellation can prevent `finish` from running.
    ///
    /// # Panics
    /// Invalid or duplicate static registration fails generation startup.
    pub fn json_driver(
        &mut self,
        handle: u64,
        exact: Spec,
        preferred_provider: Option<String>,
        begin: JsonBegin,
        finish: JsonFinish,
    ) {
        Route::register(
            &mut self.1.json,
            handle,
            exact,
            preferred_provider,
            begin,
            finish,
        );
    }
}

impl<B: BundleAuthor> Generation<B> {
    fn driver_granted(&self) -> Res<bool> {
        let grants = &self.2.0.get().ok_or(PRECOND)?.granted;
        Ok(grants
            .iter()
            .any(|g| g.interface_id == directory::ID && g.revision >= directory::INVOKE.id.since))
    }

    fn check_driver(&self, handle: u64) -> Res<()> {
        ok(
            self.4.0.contains_key(&driver::ID)
                && self
                    .3
                    .get(&driver::ID)
                    .is_some_and(|hs| hs.contains(&handle))
                && !lock(&self.2.2).contains(&handle),
            NOT_FOUND,
        )
    }
}

impl<B: BundleAuthor> rt::BinaryDriver for Generation<B> {
    fn transform<'a>(
        &'a self,
        handle: u64,
        schema: &[u8; 32],
        provider: Option<&str>,
        payload: &'a [u8],
    ) -> Res<rt::BinaryStep<'a>> {
        ok(self.driver_granted()?, DENIED)?;
        let route = self.4.1.binary.get(&handle).ok_or(UNIMPL)?;
        self.check_driver(handle)?;
        ok(&route.schema == schema, INVALID)?;
        match provider {
            None => Ok((&route.header, (route.begin)(payload)?)),
            Some(id) => {
                ok(route.accepts(id), INVALID)?;
                Ok((&[], (route.finish)(id, payload)?))
            }
        }
    }
}

impl<B: BundleAuthor> rt::JsonDriver for Generation<B> {
    fn begin<'a>(&'a self, handle: u64, args: rt::JsonArgs<'a>) -> Res<Option<rt::BinaryStep<'a>>> {
        if !self.driver_granted()? {
            return Ok(None);
        }
        let Some(route) = self.4.1.json.get(&handle) else {
            return Ok(None);
        };
        self.check_driver(handle)?;
        Ok((route.begin)(args).map(|payload| (route.header.as_slice(), payload)))
    }

    fn finish(&self, handle: u64, reply: Result<(&str, &[u8]), ffi::StatusCode>) -> Res<String> {
        ok(self.driver_granted()?, DENIED)?;
        let route = self.4.1.json.get(&handle).ok_or(UNIMPL)?;
        self.check_driver(handle)?;
        if let Ok((id, _)) = reply {
            ok(route.accepts(id), INVALID)?;
        }
        (route.finish)(reply)
    }
}

/// Append a quoted JSON string to a reusable stdout buffer. Unescaped UTF-8
/// can be copied in one piece, including multi-byte characters.
pub fn push_json_string(out: &mut String, text: &str) -> serde_json::Result<()> {
    if crate::conversion::plain_json_string(text) {
        out.push('"');
        out.push_str(text);
        out.push('"');
    } else {
        out.push_str(&serde_json::to_string(text)?);
    }
    Ok(())
}
