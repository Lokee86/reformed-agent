/// Dispatch accepted connections until shutdown, continuing after individual accept errors.
pub(super) async fn serve_connections<F>(
    mut shutdown: tokio::sync::oneshot::Receiver<()>,
    mut accept: impl FnMut() -> F,
    mut connected: impl FnMut(tokio::net::TcpStream, std::net::SocketAddr),
    accept_error: impl Fn(&std::io::Error),
) where
    F: std::future::Future<Output = std::io::Result<(tokio::net::TcpStream, std::net::SocketAddr)>>,
{
    loop {
        tokio::select! {
            connection = accept() => match connection {
                Ok((stream, peer)) => connected(stream, peer),
                Err(error) => accept_error(&error),
            },
            _ = &mut shutdown => break,
        }
    }
}

#[cfg(test)]
mod tests {
    #[tokio::test]
    async fn listener_continues_after_an_accept_error() {
        use std::cell::Cell;
        use tokio::net::{TcpListener, TcpStream};

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let client = TcpStream::connect(listener.local_addr().unwrap())
            .await
            .unwrap();
        let expected_peer = client.local_addr().unwrap();
        let (stop, stopped) = tokio::sync::oneshot::channel();
        let mut stop = Some(stop);
        let mut inject_error = true;
        let saw_error = Cell::new(false);

        let serve = super::serve_connections(
            stopped,
            || {
                let fail = std::mem::take(&mut inject_error);
                let listener = &listener;
                async move {
                    if fail {
                        Err(std::io::Error::from(std::io::ErrorKind::ConnectionAborted))
                    } else {
                        listener.accept().await
                    }
                }
            },
            |stream, peer| {
                assert!(saw_error.get());
                assert_eq!(peer, expected_peer);
                assert_eq!(stream.peer_addr().unwrap(), expected_peer);
                stop.take().unwrap().send(()).unwrap();
            },
            |error| {
                assert_eq!(error.kind(), std::io::ErrorKind::ConnectionAborted);
                assert!(!saw_error.replace(true));
            },
        );
        tokio::time::timeout(std::time::Duration::from_secs(5), serve)
            .await
            .expect("listener accepts the next connection and shuts down");
        assert!(stop.is_none());
    }
}
