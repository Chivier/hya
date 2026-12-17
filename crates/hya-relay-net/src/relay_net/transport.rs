//! Binding-independent relay transport, shared channel adapter, TLS PEM and WS close codecs.

use std::path::Path;
use std::pin::Pin;
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, Ordering},
};
use std::task::{Context, Poll};

use futures::{Sink, Stream};
use rustls_pki_types::{CertificateDer, pem::PemObject};
use tokio::sync::mpsc;
use tokio_util::sync::PollSender;

use crate::relay_net::proto::{
    Chunk, HostFrame, ProxyToHost, RelayError, RelayErrorCode, chunk, proxy_to_host,
};

use tokio_tungstenite::tungstenite::Error as WsError;

pub(crate) fn ws_err(e: &WsError) -> TransportError {
    if matches!(e, WsError::ConnectionClosed | WsError::AlreadyClosed) {
        TransportError::Closed
    } else {
        TransportError::Transport(format!("WS: {e}"))
    }
}

pub const WS_CLOSE_ERROR_BASE: u16 = 4000;
pub const WS_CLOSE_UNSUPPORTED_DATA: u16 = 1003;
pub const NOT_FOUND_BODY: &str = "hya relay";
const MAX_CLOSE_REASON: usize = 123;

err_enum!(TransportError {
    Closed => "relay transport closed",
    Status { code: RelayErrorCode, message: String } => "relay peer error {code:?}: {message}",
    Decode(#[from] prost::DecodeError) => "relay frame decode failed: {0}",
    Transport(String) => "relay transport failed: {0}",
});
impl From<RelayError> for TransportError {
    fn from(e: RelayError) -> Self {
        Self::Status {
            code: e.error_code(),
            message: e.message,
        }
    }
}

pub(crate) trait FinalError: Sized {
    fn final_error(&self) -> Option<&RelayError>;
    fn into_result(self) -> Result<Self, RelayError>;
}
macro_rules! impl_final_error {
    ($($ty:ty => $path:path),*) => {$(
        impl FinalError for $ty {
            fn final_error(&self) -> Option<&RelayError> { match &self.frame { Some($path(e)) => Some(e), _ => None } }
            fn into_result(self) -> Result<Self, RelayError> { match self.frame { Some($path(e)) => Err(e), frame => Ok(Self { frame }) } }
        }
    )*};
}
impl_final_error!(ProxyToHost => proxy_to_host::Frame::Error, Chunk => chunk::Frame::Error);

pub trait RelayTransport<Tx, Rx>:
    Sink<Tx, Error = TransportError> + Stream<Item = Result<Rx, TransportError>> + Send
{
}
impl<T, Tx, Rx> RelayTransport<Tx, Rx> for T where
    T: Sink<Tx, Error = TransportError> + Stream<Item = Result<Rx, TransportError>> + Send
{
}

pub type BoxedTransport<Tx, Rx> = Pin<Box<dyn RelayTransport<Tx, Rx>>>;
pub type HostControlTransport = BoxedTransport<HostFrame, ProxyToHost>;
pub type ProxyControlTransport = BoxedTransport<ProxyToHost, HostFrame>;
pub type ChunkTransport = BoxedTransport<Chunk, Chunk>;
pub type IncomingStream<Rx> = Pin<Box<dyn Stream<Item = Result<Rx, TransportError>> + Send>>;
type DropHook<Rx> = Box<dyn FnOnce(bool, Option<IncomingStream<Rx>>) + Send>;

pub(crate) fn load_pem_certs(p: &Path, kind: &str) -> Result<Vec<CertificateDer<'static>>, String> {
    let it = CertificateDer::pem_file_iter(p).and_then(Iterator::collect::<Result<Vec<_>, _>>);
    let certs = it.map_err(|e| format!("{kind} {}: {e}", p.display()))?;
    if certs.is_empty() {
        return Err(format!("no cert in {}", p.display()));
    }
    Ok(certs)
}
pub(crate) fn transport_tls_provider() -> Arc<rustls::crypto::CryptoProvider> {
    Arc::new(rustls::crypto::aws_lc_rs::default_provider())
}
pub(crate) fn ws_error_close(code: RelayErrorCode, msg: &str) -> (u16, &str) {
    let c = if code == RelayErrorCode::Unspecified {
        RelayErrorCode::Unknown
    } else {
        code
    };
    let mut end = msg.len().min(MAX_CLOSE_REASON);
    while !msg.is_char_boundary(end) {
        end -= 1;
    }
    (WS_CLOSE_ERROR_BASE + c as u16, &msg[..end])
}
pub(crate) fn ws_close_to_err(code: u16, reason: &str) -> Option<TransportError> {
    if matches!(code, 1000 | 1001) {
        return None;
    }
    if let Some(r) = code.checked_sub(WS_CLOSE_ERROR_BASE).filter(|c| *c < 1000) {
        let code = RelayErrorCode::try_from(i32::from(r)).unwrap_or(RelayErrorCode::Unknown);
        return Some(TransportError::Status {
            code,
            message: reason.into(),
        });
    }
    Some(TransportError::Transport(format!(
        "WS close {code}: {reason}"
    )))
}

pub struct ChanTransport<Tx: Send + 'static, Rx> {
    sink: PollSender<Tx>,
    inc: Option<IncomingStream<Rx>>,
    closed: bool,
    close_sink: bool,
    stop_on_err: bool,
    on_close: Option<Arc<AtomicBool>>,
    werr: Option<Arc<Mutex<Option<TransportError>>>>,
    on_drop: Option<DropHook<Rx>>,
}
impl<Tx: Send + 'static, Rx> ChanTransport<Tx, Rx> {
    pub fn basic(tx: mpsc::Sender<Tx>, inc: IncomingStream<Rx>) -> Self {
        Self::new(tx, inc, false, false, None, None, None)
    }
    pub(crate) fn new(
        tx: mpsc::Sender<Tx>,
        inc: IncomingStream<Rx>,
        close_sink: bool,
        stop_on_err: bool,
        on_close: Option<Arc<AtomicBool>>,
        werr: Option<Arc<Mutex<Option<TransportError>>>>,
        on_drop: Option<DropHook<Rx>>,
    ) -> Self {
        Self {
            sink: PollSender::new(tx),
            inc: Some(inc),
            closed: false,
            close_sink,
            stop_on_err,
            on_close,
            werr,
            on_drop,
        }
    }
    fn send_err(&self) -> TransportError {
        self.werr
            .as_ref()
            .and_then(|e| e.lock().ok()?.take())
            .unwrap_or(TransportError::Closed)
    }
}
impl<Tx: Send + 'static, Rx> Drop for ChanTransport<Tx, Rx> {
    fn drop(&mut self) {
        if let Some(f) = self.on_drop.take() {
            f(self.closed, self.inc.take());
        }
    }
}
impl<Tx: Send + 'static, Rx> Sink<Tx> for ChanTransport<Tx, Rx> {
    type Error = TransportError;
    fn poll_ready(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        if self.closed {
            return Poll::Ready(Err(self.send_err()));
        }
        self.sink.poll_reserve(cx).map_err(|_| self.send_err())
    }
    fn start_send(mut self: Pin<&mut Self>, item: Tx) -> Result<(), Self::Error> {
        if self.closed {
            return Err(self.send_err());
        }
        self.sink.send_item(item).map_err(|_| self.send_err())
    }
    fn poll_flush(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        Poll::Ready(Ok(()))
    }
    fn poll_close(mut self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        self.closed = true;
        if let Some(flag) = &self.on_close {
            flag.store(true, Ordering::SeqCst);
        }
        if self.close_sink {
            self.sink.close();
        }
        Poll::Ready(Ok(()))
    }
}
impl<Tx: Send + 'static, Rx> Stream for ChanTransport<Tx, Rx> {
    type Item = Result<Rx, TransportError>;
    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let Some(inc) = self.inc.as_mut() else {
            return Poll::Ready(None);
        };
        let res = inc.as_mut().poll_next(cx);
        if matches!(res, Poll::Ready(None))
            || (self.stop_on_err && matches!(res, Poll::Ready(Some(Err(_)))))
        {
            self.inc = None;
        }
        res
    }
}
