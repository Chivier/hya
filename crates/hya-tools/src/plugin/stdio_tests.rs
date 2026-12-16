//! Contracts for both stdio clients. Their transport errors have different types.

pub(super) struct PendingReader(pub(super) Option<tokio::sync::oneshot::Sender<()>>);

impl tokio::io::AsyncRead for PendingReader {
    fn poll_read(
        self: std::pin::Pin<&mut Self>,
        _cx: &mut std::task::Context<'_>,
        _buf: &mut tokio::io::ReadBuf<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::task::Poll::Pending
    }
}

impl Drop for PendingReader {
    fn drop(&mut self) {
        if let Some(sender) = self.0.take() {
            let _ = sender.send(());
        }
    }
}

macro_rules! common_stdio_cases {
    ($client:ident, $error:ident) => {
        async fn shutdown_joins_idle_reader_while_client_clones_survive() {
            let (dropped, mut observed) = tokio::sync::oneshot::channel();
            let client = $client::new(PendingReader(Some(dropped)), tokio::io::sink());
            let retained = client.clone();
            tokio::time::timeout(std::time::Duration::from_secs(2), client.shutdown())
                .await
                .unwrap();
            assert!(
                observed.try_recv().is_ok(),
                "reader must be destroyed before shutdown returns"
            );
            assert!(matches!(
                retained
                    .call("after-stop", json!({}), std::time::Duration::from_secs(1))
                    .await,
                Err($error::Closed)
            ));
            tokio::time::timeout(std::time::Duration::from_secs(2), client.shutdown())
                .await
                .unwrap();
        }

        async fn response_wins_over_a_stalled_batch_flush() {
            use std::time::Duration;

            let (writer, peer_read) = duplex(256);
            let (mut peer_write, reader) = duplex(256);
            let client = $client::new(reader, writer);
            let call = client.call("first", json!({}), Duration::from_secs(1));
            let later = client.notify("later", json!("x".repeat(4096)));
            let mut later = std::pin::pin!(later);
            let mut call = std::pin::pin!(call);

            // Poll both producers before the writer can form its batch.
            tokio::select! {
                biased;
                result = &mut call => panic!("request completed early: {result:?}"),
                () = std::future::ready(()) => {}
            }
            tokio::select! {
                biased;
                result = &mut later => panic!("notification completed early: {result:?}"),
                () = std::future::ready(()) => {}
            }

            let peer = async {
                let mut lines = BufReader::new(peer_read).lines();
                let request: serde_json::Value =
                    serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
                assert_eq!(request["method"], "first");
                let reply = json!({"jsonrpc":"2.0", "id":request["id"], "result":true});
                peer_write
                    .write_all(format!("{reply}\n").as_bytes())
                    .await
                    .unwrap();
                // Keep the peer alive without reading the rest of the larger frame.
                lines
            };
            let (result, _unread) = tokio::join!(call, peer);
            assert_eq!(result.unwrap(), json!(true));
            tokio::select! {
                biased;
                result = &mut later => panic!("later frame should still be blocked: {result:?}"),
                () = std::future::ready(()) => {}
            }
        }

        async fn notifications_preserve_broken_pipe_errors() {
            let (writer, peer_read) = duplex(256);
            let (_peer_write, reader) = duplex(256);
            drop(peer_read);
            let client = $client::new(reader, writer);
            let (first, second) = tokio::join!(
                client.notify("first", json!({})),
                client.notify("second", json!("x".repeat(8192))),
            );
            for result in [first, second] {
                assert!(
                    matches!(result, Err($error::Io(message)) if message.contains("broken pipe"))
                );
            }
        }
    };
}
pub(super) use common_stdio_cases;
