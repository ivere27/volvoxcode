use crate::browser_host::{self, TargetInfo};
use serde_json::{json, Value};
use std::io::ErrorKind;
use std::net::TcpListener;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

fn accept_tcp(listener: &TcpListener) -> std::net::TcpStream {
    loop {
        match listener.accept() {
            Ok((stream, _)) => return stream,
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(e) => panic!("MockCdpServer accept failed: {e}"),
        }
    }
}

fn accept_ws(
    stream: std::net::TcpStream,
) -> tokio_tungstenite::tungstenite::WebSocket<std::net::TcpStream> {
    let mut res = tokio_tungstenite::tungstenite::accept(stream);
    loop {
        match res {
            Ok(socket) => return socket,
            Err(tokio_tungstenite::tungstenite::HandshakeError::Interrupted(mid)) => {
                res = mid.handshake();
            }
            Err(e) => panic!("MockCdpServer WebSocket handshake failed: {e}"),
        }
    }
}

pub struct MockCdpServer {
    pub port: u16,
    thread: Option<JoinHandle<()>>,
}

impl MockCdpServer {
    pub fn start(
        connections: usize,
        timeout: Duration,
        mut respond: impl FnMut(&Value, usize) -> Value + Send + 'static,
    ) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let thread = std::thread::spawn(move || {
            for conn in 0..connections {
                let stream = accept_tcp(&listener);
                stream.set_read_timeout(Some(timeout)).unwrap();
                let mut socket = accept_ws(stream);
                let mut idle_deadline = Instant::now() + timeout;
                loop {
                    let message = match socket.read() {
                        Ok(m) => {
                            idle_deadline = Instant::now() + timeout;
                            m
                        }
                        Err(tokio_tungstenite::tungstenite::Error::Io(ref e))
                            if e.kind() == ErrorKind::Interrupted
                                && Instant::now() < idle_deadline =>
                        {
                            // Linux never auto-restarts recv() on sockets with SO_RCVTIMEO
                            // after a signal (EINTR); retry until the real idle timeout.
                            continue;
                        }
                        Err(_) => break,
                    };
                    if !message.is_text() {
                        continue;
                    }
                    let Ok(text) = message.to_text() else {
                        continue;
                    };
                    let request: Value = serde_json::from_str(text).unwrap();
                    let payload = respond(&request, conn);
                    let mut send_res = socket.send(tokio_tungstenite::tungstenite::Message::Text(
                        payload.to_string().into(),
                    ));
                    while let Err(tokio_tungstenite::tungstenite::Error::Io(ref e)) = send_res {
                        if e.kind() != ErrorKind::Interrupted {
                            break;
                        }
                        send_res = socket.flush();
                    }
                    if send_res.is_err() {
                        break;
                    }
                }
            }
        });
        Self {
            port,
            thread: Some(thread),
        }
    }

    pub fn start_results(
        connections: usize,
        timeout: Duration,
        mut respond: impl FnMut(&Value, usize) -> Value + Send + 'static,
    ) -> Self {
        Self::start(connections, timeout, move |request, conn| {
            json!({
                "id": request["id"],
                "result": respond(request, conn),
            })
        })
    }

    pub fn target(&self, id: &str, url: &str) -> TargetInfo {
        TargetInfo {
            id: id.into(),
            target_type: "page".into(),
            title: String::new(),
            url: url.into(),
            ws_url: format!("ws://127.0.0.1:{}/devtools/page/{id}", self.port),
        }
    }

    pub fn gemini_target(&self) -> TargetInfo {
        self.target("fixture", browser_host::GEMINI_APP_URL)
    }

    pub fn join(mut self) {
        if let Some(thread) = self.thread.take() {
            thread.join().unwrap();
        }
    }
}
