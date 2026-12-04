//! Node `net.Socket` / `stream.Duplex` behavior the engine relies on (design P7). No Node source file.
//!
//! One [`Socket`] wraps an async byte stream (plain TCP or TLS) and gives what the Node code reads from a socket:
//!
//! - **Write queue**: [`Socket::write`] adds the bytes to `writable_length()` and, like libuv's `uv_write`, first tries to
//!   write them to the stream at once; what the stream does not take stays queued and counts until it is written. `write`
//!   returns `false` when the length reaches the high-water mark (`DEFAULT_HIGH_WATER_MARK`, Node 22
//!   `stream.getDefaultHighWaterMark(false)` = 65536); that sets `writable_need_drain()`, and once the queue is empty
//!   `SocketListener::drain` is called (`'drain'`). Used by the 256 KiB write-backlog close of the RTMP connection
//!   (`node:src/rtmp/connection.ts:627`).
//! - **Flush**: a stream may accept bytes it has not sent (`tokio_rustls` keeps ciphertext in rustls's buffer when TCP would
//!   block). Bytes the stream accepted count in `writable_length()` until `poll_flush` completed, as they are not out yet; the
//!   I/O task polls `poll_flush` with its own waker until it does (a plain TCP stream flushes at once, so there the
//!   accounting is that of the bytes accepted).
//! - **Read side**: a `Readable` in paused/flowing mode. While paused (or before a listener exists) the socket keeps
//!   reading into its buffer until the buffer holds the high-water mark, then stops reading; end of input is noticed also
//!   while paused when the buffer is empty (Node's `read(0)` after `push(null)`). `resume()` flows buffered chunks in a
//!   microtask (Node: `process.nextTick`).
//! - `end()`, `destroy()`, `destroy_soon()`, `writable()`; `'close'` comes from `set_immediate` after the destroy (Node: close
//!   callbacks phase), `'error'` before it. With `allowHalfOpen: false` the write side is ended after `'end'`, and the socket
//!   is destroyed when both sides are done (`autoDestroy`).
//!
//! All events are delivered as top-level callbacks (`evloop::run_callback`). One I/O task per socket polls the read and
//! the write side with one waker, so a TLS stream is never polled from two tasks. Must be used on the engine thread inside
//! a `LocalSet`.

use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::future::poll_fn;
use std::io;
use std::pin::Pin;
use std::rc::Rc;
use std::task::{Context, Poll, Waker};

use bytes::{Buf, Bytes, BytesMut};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};

use crate::evloop;
use crate::nodeerr;

/// Node 22 `stream.getDefaultHighWaterMark(false)`: the default `highWaterMark` of `net.Socket` (read and write side).
pub const DEFAULT_HIGH_WATER_MARK: usize = 64 * 1024;

/// libuv's read buffer size (a `data` event carries at most this many bytes).
const READ_CHUNK: usize = 64 * 1024;

pub trait AsyncStream: AsyncRead + AsyncWrite + Unpin + 'static {}
impl<T: AsyncRead + AsyncWrite + Unpin + 'static> AsyncStream for T {}

/// The events of a socket (`'data'`, `'end'`, `'drain'`, `'error'`, `'close'`). All methods take `&self`.
pub trait SocketListener {
    fn data(&self, chunk: Bytes);
    fn end(&self);
    fn drain(&self) {}
    /// `err.code` of the error (`None` when Node's error would have no `code`). Always followed by `close`.
    fn error(&self, code: Option<String>);
    fn close(&self);
}

/// The Node `code` of an I/O error (`ECONNRESET`, `EPIPE`, ...), when it has one.
pub fn io_error_code(e: &io::Error) -> Option<String> {
    if let Some(c) = nodeerr::io_error_code(e) {
        return Some(c);
    }
    match e.kind() {
        io::ErrorKind::ConnectionReset => Some("ECONNRESET".into()),
        io::ErrorKind::BrokenPipe => Some("EPIPE".into()),
        io::ErrorKind::ConnectionAborted => Some("ECONNABORTED".into()),
        io::ErrorKind::TimedOut => Some("ETIMEDOUT".into()),
        _ => None,
    }
}

enum IoEvent {
    Exit,
    Chunk(Bytes),
    Eof,
    ReadError(io::Error),
    WriteError(io::Error),
    Flushed,
    Finished,
}

pub struct Socket {
    stream: RefCell<Option<Box<dyn AsyncStream>>>,
    listener: RefCell<Option<Rc<dyn SocketListener>>>,
    close_hooks: RefCell<Vec<Box<dyn FnOnce()>>>,
    /// Waker of the I/O task.
    waker: RefCell<Option<Waker>>,
    // readable side
    flowing: Cell<bool>,
    rbuf: RefCell<VecDeque<Bytes>>,
    rlen: Cell<usize>,
    eof: Cell<bool>,
    end_emitted: Cell<bool>,
    // writable side
    wq: RefCell<VecDeque<Bytes>>,
    wlen: Cell<usize>,
    /// Bytes the stream accepted (still in `wlen`) that are not flushed yet.
    unflushed: Cell<usize>,
    need_drain: Cell<bool>,
    ended: Cell<bool>,
    shutdown_done: Cell<bool>,
    finished: Cell<bool>,
    destroy_after_finish: Cell<bool>,
    destroyed: Cell<bool>,
    close_emitted: Cell<bool>,
}

impl Socket {
    /// Wraps `stream` and starts its I/O task (reading starts at once, as a Node server socket does).
    pub fn new(stream: Box<dyn AsyncStream>) -> Rc<Socket> {
        let s = Rc::new(Socket {
            stream: RefCell::new(Some(stream)),
            listener: RefCell::new(None),
            close_hooks: RefCell::new(Vec::new()),
            waker: RefCell::new(None),
            flowing: Cell::new(false),
            rbuf: RefCell::new(VecDeque::new()),
            rlen: Cell::new(0),
            eof: Cell::new(false),
            end_emitted: Cell::new(false),
            wq: RefCell::new(VecDeque::new()),
            wlen: Cell::new(0),
            unflushed: Cell::new(0),
            need_drain: Cell::new(false),
            ended: Cell::new(false),
            shutdown_done: Cell::new(false),
            finished: Cell::new(false),
            destroy_after_finish: Cell::new(false),
            destroyed: Cell::new(false),
            close_emitted: Cell::new(false),
        });
        tokio::task::spawn_local(io_task(Rc::clone(&s)));
        s
    }

    /// Adds the listener (`socket.on("data" …)`): like the first `'data'` listener it starts the flow.
    pub fn listen(self: &Rc<Self>, l: Rc<dyn SocketListener>) {
        *self.listener.borrow_mut() = Some(l);
        self.resume();
    }

    /// `socket.once("close", f)` for code that is not the main listener; runs before the listener's `close`.
    pub fn once_close(&self, f: impl FnOnce() + 'static) {
        self.close_hooks.borrow_mut().push(Box::new(f));
    }

    fn listener(&self) -> Option<Rc<dyn SocketListener>> {
        self.listener.borrow().clone()
    }

    fn kick(&self) {
        if let Some(w) = self.waker.borrow().as_ref() {
            w.wake_by_ref();
        }
    }

    // ------------------------------------------------------------ readable side

    /// `socket.pause()`: no more `data` events until `resume()`; the socket keeps reading into its buffer up to the
    /// high-water mark.
    pub fn pause(&self) {
        self.flowing.set(false);
    }

    /// `socket.resume()`: flowing mode at once, buffered chunks are delivered in a microtask.
    pub fn resume(self: &Rc<Self>) {
        self.flowing.set(true);
        let s = Rc::clone(self);
        evloop::queue_microtask(move || s.flow());
    }

    fn flow(self: &Rc<Self>) {
        while self.flowing.get() && !self.destroyed.get() {
            let Some(c) = self.rbuf.borrow_mut().pop_front() else {
                break;
            };
            self.rlen.set(self.rlen.get() - c.len());
            if let Some(l) = self.listener() {
                l.data(c);
            }
        }
        if self.rbuf.borrow().is_empty() && self.eof.get() {
            self.emit_end();
        }
        self.kick(); // reading may be allowed again
    }

    fn on_chunk(&self, chunk: Bytes) {
        if self.destroyed.get() {
            return;
        }
        if self.flowing.get() && self.rbuf.borrow().is_empty() {
            if let Some(l) = self.listener() {
                l.data(chunk);
            }
        } else {
            self.rlen.set(self.rlen.get() + chunk.len());
            self.rbuf.borrow_mut().push_back(chunk);
        }
    }

    fn on_eof(self: &Rc<Self>) {
        if self.destroyed.get() {
            return;
        }
        self.eof.set(true);
        let s = Rc::clone(self);
        evloop::queue_microtask(move || s.emit_end());
    }

    fn emit_end(self: &Rc<Self>) {
        if self.destroyed.get()
            || self.end_emitted.get()
            || !self.eof.get()
            || !self.rbuf.borrow().is_empty()
        {
            return;
        }
        self.end_emitted.set(true);
        if let Some(l) = self.listener() {
            l.end();
        }
        if self.destroyed.get() {
            return;
        }
        // allowHalfOpen false: the write side ends with the read side; both done = autoDestroy.
        self.end();
        if self.finished.get() {
            self.destroy();
        }
    }

    // ------------------------------------------------------------ writable side

    pub fn writable(&self) -> bool {
        !self.ended.get() && !self.destroyed.get()
    }

    /// `socket.writableLength`: bytes accepted by `write` and not yet taken by the stream.
    pub fn writable_length(&self) -> usize {
        self.wlen.get()
    }

    pub fn writable_need_drain(&self) -> bool {
        self.need_drain.get()
    }

    pub fn writable_high_water_mark(&self) -> usize {
        DEFAULT_HIGH_WATER_MARK
    }

    pub fn destroyed(&self) -> bool {
        self.destroyed.get()
    }

    /// `socket.write(data)`. Returns `false` when `writable_length() >= highWaterMark` (the caller should wait for
    /// `drain`) or when the socket cannot be written any more.
    pub fn write(self: &Rc<Self>, data: Bytes) -> bool {
        if self.ended.get() || self.destroyed.get() {
            return false;
        }
        let mut data = data;
        self.wlen.set(self.wlen.get() + data.len());
        let ok = self.wlen.get() < DEFAULT_HIGH_WATER_MARK;
        if !ok {
            self.need_drain.set(true);
        }
        if !data.is_empty() {
            if self.wq.borrow().is_empty() {
                // libuv writes at once when nothing is queued; a Pending is followed by a kick below.
                let mut cx = Context::from_waker(Waker::noop());
                while !data.is_empty() {
                    match self.poll_stream_write(&mut cx, &data) {
                        Poll::Ready(Ok(n)) if n > 0 => {
                            data.advance(n);
                            self.unflushed.set(self.unflushed.get() + n);
                        }
                        Poll::Ready(Err(e)) => {
                            self.destroy_with_error(e);
                            return false;
                        }
                        _ => break,
                    }
                }
                // What the stream took is out when it flushes at once (TCP); otherwise (TLS with the socket full) it stays
                // counted and the I/O task, kicked below, flushes with its own waker.
                if self.unflushed.get() > 0 {
                    match self.poll_stream_flush(&mut cx) {
                        Poll::Ready(Ok(())) => self.settle_unflushed(),
                        Poll::Ready(Err(e)) => {
                            self.destroy_with_error(e);
                            return false;
                        }
                        Poll::Pending => self.kick(),
                    }
                }
            }
            if !data.is_empty() {
                self.wq.borrow_mut().push_back(data);
                self.kick();
            }
        }
        if self.need_drain.get() && self.wq.borrow().is_empty() {
            let s = Rc::clone(self);
            evloop::queue_microtask(move || s.after_write());
        }
        ok
    }

    /// The stream flushed what it had accepted: those bytes are no longer counted.
    fn settle_unflushed(&self) {
        let n = self.unflushed.replace(0);
        self.wlen.set(self.wlen.get() - n);
    }

    fn after_write(&self) {
        if self.ended.get() || self.destroyed.get() {
            return;
        }
        if self.wlen.get() == 0 && self.wq.borrow().is_empty() && self.need_drain.get() {
            self.need_drain.set(false);
            if let Some(l) = self.listener() {
                l.drain();
            }
        }
    }

    /// `socket.end()`: the queued bytes are written, then the write side is shut down.
    pub fn end(&self) {
        if self.ended.get() || self.destroyed.get() {
            return;
        }
        self.ended.set(true);
        self.kick();
    }

    /// `socket.destroySoon()`: ends the write side and destroys the socket when it is finished.
    pub fn destroy_soon(self: &Rc<Self>) {
        if self.destroyed.get() {
            return;
        }
        if self.writable() {
            self.end();
        }
        if self.finished.get() {
            self.destroy();
        } else {
            self.destroy_after_finish.set(true);
        }
    }

    fn on_finish(self: &Rc<Self>) {
        self.finished.set(true);
        if self.destroy_after_finish.get() || self.end_emitted.get() {
            self.destroy();
        }
    }

    // ------------------------------------------------------------ destroy

    /// `socket.destroy()`: the stream is closed at once (queued bytes are dropped), `'close'` follows in the immediate phase.
    pub fn destroy(self: &Rc<Self>) {
        self.destroy_inner(None);
    }

    fn destroy_with_error(self: &Rc<Self>, e: io::Error) {
        self.destroy_inner(Some(e));
    }

    fn destroy_inner(self: &Rc<Self>, err: Option<io::Error>) {
        if self.destroyed.replace(true) {
            return;
        }
        let stream = self.stream.borrow_mut().take();
        drop(stream);
        self.wq.borrow_mut().clear();
        self.wlen.set(0);
        self.unflushed.set(0);
        self.rbuf.borrow_mut().clear();
        self.rlen.set(0);
        self.kick(); // the I/O task exits
        if let Some(e) = err {
            let s = Rc::clone(self);
            let code = io_error_code(&e);
            evloop::queue_microtask(move || {
                if let Some(l) = s.listener() {
                    l.error(code);
                }
            });
        }
        let s = Rc::clone(self);
        evloop::set_immediate(move || s.emit_close());
    }

    fn emit_close(&self) {
        if self.close_emitted.replace(true) {
            return;
        }
        let hooks: Vec<_> = self.close_hooks.borrow_mut().drain(..).collect();
        for h in hooks {
            h();
        }
        let l = self.listener.borrow_mut().take();
        if let Some(l) = l {
            l.close();
        }
    }

    // ------------------------------------------------------------ stream access

    fn poll_stream_write(&self, cx: &mut Context<'_>, buf: &[u8]) -> Poll<io::Result<usize>> {
        let mut g = self.stream.borrow_mut();
        match g.as_mut() {
            Some(s) => Pin::new(&mut **s).poll_write(cx, buf),
            None => Poll::Ready(Err(io::ErrorKind::BrokenPipe.into())),
        }
    }

    fn poll_stream_flush(&self, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let mut g = self.stream.borrow_mut();
        match g.as_mut() {
            Some(s) => Pin::new(&mut **s).poll_flush(cx),
            None => Poll::Ready(Ok(())),
        }
    }

    fn poll_io(&self, cx: &mut Context<'_>, scratch: &mut BytesMut) -> Poll<IoEvent> {
        if self.destroyed.get() {
            return Poll::Ready(IoEvent::Exit);
        }
        {
            let mut w = self.waker.borrow_mut();
            if !w.as_ref().is_some_and(|w| w.will_wake(cx.waker())) {
                *w = Some(cx.waker().clone());
            }
        }
        // write side: queued bytes, then the shutdown after end()
        let mut flushed = false;
        loop {
            let front = self.wq.borrow().front().cloned();
            let Some(front) = front else {
                break;
            };
            match self.poll_stream_write(cx, &front) {
                Poll::Ready(Ok(0)) => {
                    return Poll::Ready(IoEvent::WriteError(io::ErrorKind::WriteZero.into()));
                }
                Poll::Ready(Ok(n)) => {
                    {
                        let mut q = self.wq.borrow_mut();
                        if let Some(b) = q.front_mut() {
                            b.advance(n);
                            if b.is_empty() {
                                q.pop_front();
                            }
                        }
                    }
                    self.unflushed.set(self.unflushed.get() + n);
                }
                Poll::Ready(Err(e)) => return Poll::Ready(IoEvent::WriteError(e)),
                Poll::Pending => break,
            }
        }
        // What the stream accepted but has not sent (TLS) is flushed here, with this task's waker.
        if self.unflushed.get() > 0 {
            match self.poll_stream_flush(cx) {
                Poll::Ready(Ok(())) => {
                    self.settle_unflushed();
                    flushed = true;
                }
                Poll::Ready(Err(e)) => return Poll::Ready(IoEvent::WriteError(e)),
                Poll::Pending => {}
            }
        }
        if flushed {
            return Poll::Ready(IoEvent::Flushed);
        }
        if self.ended.get()
            && self.wq.borrow().is_empty()
            && self.unflushed.get() == 0
            && !self.shutdown_done.get()
        {
            let r = {
                let mut g = self.stream.borrow_mut();
                match g.as_mut() {
                    Some(s) => Pin::new(&mut **s).poll_shutdown(cx),
                    None => Poll::Ready(Ok(())),
                }
            };
            match r {
                Poll::Ready(Ok(())) => {
                    self.shutdown_done.set(true);
                    return Poll::Ready(IoEvent::Finished);
                }
                Poll::Ready(Err(e)) => return Poll::Ready(IoEvent::WriteError(e)),
                Poll::Pending => {}
            }
        }
        // read side
        if !self.eof.get() && self.rlen.get() < DEFAULT_HIGH_WATER_MARK {
            if scratch.len() < READ_CHUNK / 4 {
                *scratch = BytesMut::zeroed(READ_CHUNK);
            }
            let mut rb = ReadBuf::new(&mut scratch[..]);
            let r = {
                let mut g = self.stream.borrow_mut();
                match g.as_mut() {
                    Some(s) => Pin::new(&mut **s).poll_read(cx, &mut rb),
                    None => Poll::Ready(Ok(())),
                }
            };
            match r {
                Poll::Ready(Ok(())) => {
                    let n = rb.filled().len();
                    if n == 0 {
                        return Poll::Ready(IoEvent::Eof);
                    }
                    return Poll::Ready(IoEvent::Chunk(scratch.split_to(n).freeze()));
                }
                Poll::Ready(Err(e)) => return Poll::Ready(IoEvent::ReadError(e)),
                Poll::Pending => {}
            }
        }
        Poll::Pending
    }
}

async fn io_task(s: Rc<Socket>) {
    let mut scratch = BytesMut::new();
    loop {
        let ev = poll_fn(|cx| s.poll_io(cx, &mut scratch)).await;
        match ev {
            IoEvent::Exit => return,
            IoEvent::Chunk(b) => evloop::run_callback(|| s.on_chunk(b)),
            IoEvent::Eof => evloop::run_callback(|| s.on_eof()),
            // A TLS peer that closes the TCP connection without close_notify is end of input, not an error.
            IoEvent::ReadError(e) if e.kind() == io::ErrorKind::UnexpectedEof => {
                evloop::run_callback(|| s.on_eof());
            }
            IoEvent::ReadError(e) | IoEvent::WriteError(e) => {
                evloop::run_callback(|| s.destroy_with_error(e));
            }
            IoEvent::Flushed => evloop::run_callback(|| s.after_write()),
            IoEvent::Finished => evloop::run_callback(|| s.on_finish()),
        }
    }
}
