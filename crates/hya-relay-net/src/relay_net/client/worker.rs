//! Cloudflare room routing and per-direction credit. The Worker never terminates
//! Noise or TLS. Only the Host upgrade can carry the operator credential.
use std::time::Duration;

use futures::{SinkExt, StreamExt};
use tokio::{
    io::{AsyncRead, AsyncWrite},
    sync::mpsc,
    time::timeout,
};
use tokio_stream::wrappers::ReceiverStream;
use tokio_tungstenite::{WebSocketStream, tungstenite::Message};
use tonic::codegen::http;

use crate::relay_net::{
    link::RoomId,
    transport::{
        BoxedTransport, ChanTransport, FinalError, TransportError, ws_close_to_err, ws_err,
    },
};

pub(super) const PROTOCOL: &str = "hya.relay.v1.cf1";
const WINDOW: u64 = 1 << 20;
const MAX_FRAME: u64 = (1 << 18) + 6;
pub(super) struct Route {
    pub(super) room: RoomId,
    pub(super) authorization: Option<http::HeaderValue>,
}
pub(super) fn data<Tx, Rx>(
    mut sock: WebSocketStream<impl AsyncRead + AsyncWrite + Unpin + Send + 'static>,
) -> BoxedTransport<Tx, Rx>
where
    Tx: prost::Message + Send + 'static,
    Rx: prost::Message + Default + FinalError + Send + 'static,
{
    let (tx, mut outgoing) = mpsc::channel::<Tx>(8);
    let (incoming, rx) = mpsc::channel(32);
    tokio::spawn(async move {
        let (mut sent, mut ack, mut consumed) = (0u64, 0u64, 0u64);
        let mut finished = false;
        let result=async {
            loop{
                if finished && sent == ack { break; }
                let message=tokio::select!{
                    // Both halves can be dropped immediately after HTTP
                    // shutdown. Drain the queued response and authenticated
                    // close records before tearing down the WebSocket.
                    _=tokio::time::sleep(Duration::from_secs(30)), if finished || sent-ack>WINDOW-MAX_FRAME =>return Err(TransportError::Closed),
                    next=outgoing.recv(), if !finished && sent-ack<=WINDOW-MAX_FRAME =>{
                        let Some(item)=next else {finished=true;continue;};
                        let b=item.encode_to_vec();
                        if b.len() as u64>MAX_FRAME {return Err(TransportError::Closed)}
                        if b.first()==Some(&26) {sent+=b.len() as u64;}
                        Message::Binary(b.into())
                    },
                    next=sock.next()=>{
                        match next {
                            Some(Ok(Message::Text(t)))=>{
                                ack=t.strip_prefix("ack ").and_then(|s|s.parse().ok()).filter(|n|*n>ack && *n<=sent).ok_or(TransportError::Closed)?;
                                continue;
                            }
                            Some(Ok(Message::Binary(b)))=>{
                                let data=b.first()==Some(&26);
                                let len=b.len();
                                let frame=Rx::decode(b)?.into_result().map_err(TransportError::from)?;
                                let _ = incoming.send(Ok(frame)).await;
                                if !data {continue}
                                consumed+=len as u64;
                                Message::Text(format!("ack {consumed}").into())
                            }
                            Some(Ok(Message::Close(f)))=>{
                                if let Some(e)=f.and_then(|c| ws_close_to_err(u16::from(c.code),&c.reason)){return Err(e)}
                                break
                            }
                            Some(Ok(Message::Ping(_)))=>{sock.flush().await.map_err(|e|ws_err(&e))?;continue;}
                            Some(Ok(_))=>continue,
                            Some(Err(e))=>return Err(ws_err(&e)),
                            None=>break
                        }
                    }
                };
                timeout(Duration::from_secs(30),sock.send(message)).await.map_err(|_|TransportError::Closed)?.map_err(|e|ws_err(&e))?;
            }
            Ok(())
        }.await;
        if let Err(e) = result {
            let _ = incoming.send(Err(e)).await;
        }
        let _ = timeout(Duration::from_secs(1), sock.close(None)).await;
    });
    Box::pin(ChanTransport::basic(tx, Box::pin(ReceiverStream::new(rx))))
}
