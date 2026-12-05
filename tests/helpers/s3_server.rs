//! The local HTTP server of the S3Store cases (`test/recording-storage.test.ts:149-175`): records every request (method, URL,
//! headers, body) and answers as the case says (`respond`). A raw HTTP/1.1 server so a case can also leave a request
//! unanswered or send an incomplete body. Must run inside a `LocalSet`.
#![allow(dead_code)]

use std::cell::RefCell;
use std::rc::Rc;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::task::AbortHandle;

/// One request as the server received it.
#[derive(Clone, Debug)]
pub struct Seen {
    pub method: String,
    pub url: String,
    /// Names in lower case, in the order received.
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

impl Seen {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k == name)
            .map(|(_, v)| v.as_str())
    }
}

#[derive(Clone, Debug)]
pub enum Reply {
    /// `res.writeHead(status, headers).end(body)`.
    Status(u16, Vec<(String, String)>, Vec<u8>),
    /// `respond = () => {}`: never answers.
    Never,
    /// `writeHead(200, { "content-length": "10" }); write("12")`: an incomplete body, the connection stays open.
    Partial,
}

pub struct S3Server {
    pub endpoint: String,
    pub seen: Rc<RefCell<Vec<Seen>>>,
    reply: Rc<RefCell<Reply>>,
    tasks: Rc<RefCell<Vec<AbortHandle>>>,
}

impl S3Server {
    pub async fn start() -> S3Server {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port());
        let seen = Rc::new(RefCell::new(Vec::new()));
        let reply = Rc::new(RefCell::new(Reply::Status(200, vec![], vec![])));
        let tasks: Rc<RefCell<Vec<AbortHandle>>> = Rc::new(RefCell::new(Vec::new()));
        let (s, r, t) = (seen.clone(), reply.clone(), tasks.clone());
        let accept = tokio::task::spawn_local(async move {
            loop {
                let Ok((sock, _)) = listener.accept().await else {
                    break;
                };
                let h = tokio::task::spawn_local(serve(sock, s.clone(), r.clone()));
                t.borrow_mut().push(h.abort_handle());
            }
        });
        tasks.borrow_mut().push(accept.abort_handle());
        S3Server {
            endpoint,
            seen,
            reply,
            tasks,
        }
    }

    pub fn respond(&self, r: Reply) {
        *self.reply.borrow_mut() = r;
    }

    /// `afterEach`: forgets the requests and answers 200 again.
    pub fn reset(&self) {
        self.seen.borrow_mut().clear();
        self.respond(Reply::Status(200, vec![], vec![]));
    }

    pub fn close(&self) {
        for h in self.tasks.borrow().iter() {
            h.abort();
        }
    }
}

impl Drop for S3Server {
    fn drop(&mut self) {
        self.close();
    }
}

fn find(buf: &[u8], pat: &[u8]) -> Option<usize> {
    buf.windows(pat.len()).position(|w| w == pat)
}

async fn serve(mut sock: TcpStream, seen: Rc<RefCell<Vec<Seen>>>, reply: Rc<RefCell<Reply>>) {
    let mut buf: Vec<u8> = Vec::new();
    loop {
        let head_end = loop {
            if let Some(i) = find(&buf, b"\r\n\r\n") {
                break i;
            }
            let mut chunk = [0u8; 8192];
            match sock.read(&mut chunk).await {
                Ok(0) | Err(_) => return,
                Ok(n) => buf.extend_from_slice(&chunk[..n]),
            }
        };
        let head = String::from_utf8_lossy(&buf[..head_end]).into_owned();
        let mut lines = head.split("\r\n");
        let mut first = lines.next().unwrap_or("").split(' ');
        let method = first.next().unwrap_or("").to_string();
        let url = first.next().unwrap_or("").to_string();
        let headers: Vec<(String, String)> = lines
            .filter_map(|l| l.split_once(':'))
            .map(|(k, v)| (k.to_ascii_lowercase(), v.trim().to_string()))
            .collect();
        let len: usize = headers
            .iter()
            .find(|(k, _)| k == "content-length")
            .and_then(|(_, v)| v.parse().ok())
            .unwrap_or(0);
        buf.drain(..head_end + 4);
        while buf.len() < len {
            let mut chunk = [0u8; 65536];
            match sock.read(&mut chunk).await {
                Ok(0) | Err(_) => return,
                Ok(n) => buf.extend_from_slice(&chunk[..n]),
            }
        }
        let body: Vec<u8> = buf.drain(..len).collect();
        seen.borrow_mut().push(Seen {
            method,
            url,
            headers,
            body,
        });
        let r = reply.borrow().clone();
        match r {
            Reply::Never => {
                std::future::pending::<()>().await;
            }
            Reply::Partial => {
                let _ = sock
                    .write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 10\r\n\r\n12")
                    .await;
                std::future::pending::<()>().await;
            }
            Reply::Status(status, headers, body) => {
                let mut out = format!("HTTP/1.1 {status} X\r\ncontent-length: {}\r\n", body.len());
                for (k, v) in headers {
                    out.push_str(&format!("{k}: {v}\r\n"));
                }
                out.push_str("\r\n");
                let mut bytes = out.into_bytes();
                bytes.extend_from_slice(&body);
                if sock.write_all(&bytes).await.is_err() {
                    return;
                }
            }
        }
    }
}
