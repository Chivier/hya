//! Cloudflare room routing and per-direction credit. The Worker never terminates
//! Noise or TLS. Only the Host upgrade can carry the operator credential.
use super::*;

pub(super) const PROTOCOL: &str = "hya.relay.v1.cf1";
const WINDOW: u64 = 1 << 20;
const MAX_FRAME: u64 = (1 << 18) + 6;
pub(super) struct Route {
    pub(super) room: RoomId,
    pub(super) authorization: Option<http::HeaderValue>,
}
impl RelayClient {
    pub fn cloudflare(
        address: RelayAddress,
        room: RoomId,
        registration: Option<&str>,
    ) -> Result<Self, ClientError> {
        if !address.is_secure() {
            return Err(CE::Config("Cloudflare requires HTTPS".into()));
        }
        let authorization = registration
            .map(|key| {
                let mut h = http::HeaderValue::from_str(&format!("Bearer {key}"))
                    .map_err(|_| CE::Config("invalid Worker credential".into()))?;
                h.set_sensitive(true);
                Ok::<_, CE>(h)
            })
            .transpose()?;
        let mut client = Self::new(
            address,
            ClientConfig {
                transport: Transport::Ws,
                ..Default::default()
            },
        )?;
        let inner =
            Arc::get_mut(&mut client.inner).ok_or_else(|| CE::Config("shared client".into()))?;
        inner.worker = Some(Route {
            room,
            authorization,
        });
        Ok(client)
    }
}

pub(super) fn data<Tx, Rx>(mut sock: WebSocketStream<Box<dyn Io>>) -> BoxedTransport<Tx, Rx>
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
