use std::{
    io::{Read, Write},
    net::{SocketAddr, TcpStream},
    time::Duration,
};

use super::*;

fn send(address: SocketAddr, method: &str, path: &str) -> TcpStream {
    let mut stream = TcpStream::connect(address).expect("connect");
    stream
        .set_read_timeout(Some(Duration::from_secs(20)))
        .unwrap();
    write!(
        stream,
        "{method} {path} HTTP/1.1\r\nhost: localhost\r\nauthorization: Bearer session-secret\r\ncontent-length: 0\r\n\r\n"
    )
    .unwrap();
    stream
}

/// The server's runtime is dropped as soon as serving returns, as in the CLI.
#[test]
fn shutdown_reply_and_open_connections_finish_before_the_runtime_is_dropped() {
    let (address_tx, address_rx) = std::sync::mpsc::channel();
    let server = std::thread::spawn(move || {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async {
            let (state, server, _dir) = test_state().await;
            let mut shutdown = state.shutdown.subscribe();
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            address_tx
                .send((
                    listener.local_addr().unwrap(),
                    session_uri("/events", &server),
                ))
                .unwrap();
            serve_connections(listener, state, &mut shutdown)
                .await
                .unwrap();
        });
    });
    let (address, events_path) = address_rx.recv().expect("server address");

    let mut events = send(address, "GET", &events_path);
    let mut head = [0; 256];
    let read = events.read(&mut head).unwrap();
    let head = String::from_utf8_lossy(&head[..read]);
    assert!(head.starts_with("HTTP/1.1 200"), "{head:?}");
    // Never sends a request, so only the server can close it.
    let _idle = TcpStream::connect(address).unwrap();

    // Admitted, but still waiting for its body when the server stops.
    let mut pending = TcpStream::connect(address).unwrap();
    pending
        .set_read_timeout(Some(Duration::from_secs(20)))
        .unwrap();
    pending
        .write_all(b"POST /request HTTP/1.1\r\nhost: localhost\r\nauthorization: Bearer session-secret\r\nexpect: 100-continue\r\ncontent-length: 2\r\n\r\n")
        .unwrap();
    let mut ready = [0; 25];
    pending.read_exact(&mut ready).unwrap();
    assert_eq!(&ready, b"HTTP/1.1 100 Continue\r\n\r\n");

    let mut reply = String::new();
    send(address, "POST", "/shutdown")
        .read_to_string(&mut reply)
        .unwrap();
    assert!(reply.starts_with("HTTP/1.1 200"), "{reply:?}");
    assert!(reply.contains("\"ok\":true"), "{reply:?}");
    let mut rest = String::new();
    events.read_to_string(&mut rest).unwrap();
    assert!(rest.contains("shutdown"), "{rest:?}");

    std::thread::sleep(Duration::from_millis(100));
    pending.write_all(b"{}").unwrap();
    let mut reply = String::new();
    pending.read_to_string(&mut reply).unwrap();
    assert!(reply.starts_with("HTTP/1.1 "), "{reply:?}");
    server.join().unwrap();
}
