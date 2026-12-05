use std::collections::{HashMap, VecDeque};
use std::io;
use std::sync::{Arc, Mutex};

use base64::{Engine, engine::general_purpose::STANDARD};
use serde_json::json;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::sync::{Notify, mpsc};
use tokio_util::sync::CancellationToken;

use super::wire::{self, Control, DATA_SIZE, Frame, MAX_STREAM_ID, WINDOW, invalid};

pub(super) const MAX_STREAMS: usize = 64;
const QUERY_LIMIT: usize = 4096;
const FRAME_QUEUE: usize = 64;

pub(super) struct Mux {
    inner: Mutex<Inner>,
    send: mpsc::Sender<Frame>,
    cancel: CancellationToken,
}

struct Inner {
    next_id: u32,
    streams: HashMap<u32, Arc<StreamState>>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Connect,
    Query,
}

struct StreamState {
    kind: Kind,
    progress: Mutex<Progress>,
    changed: Notify,
    cancelled: CancellationToken,
}

struct Progress {
    opened: bool,
    peer_fin: bool,
    send_credit: usize,
    receive_credit: usize,
    received: VecDeque<u8>,
}

pub(super) struct Stream {
    id: u32,
    state: Arc<StreamState>,
    mux: Arc<Mux>,
}

impl Mux {
    pub fn start(
        io: impl AsyncRead + AsyncWrite + Unpin + Send + 'static,
        cancel: CancellationToken,
        hello_id: u32,
    ) -> Arc<Self> {
        let (send, mut outgoing) = mpsc::channel(FRAME_QUEUE);
        let mux = Arc::new(Self {
            inner: Mutex::new(Inner {
                next_id: hello_id + 1,
                streams: HashMap::new(),
            }),
            send,
            cancel,
        });
        let link = Arc::clone(&mux);
        tokio::spawn(async move {
            let (mut reader, mut writer) = tokio::io::split(io);
            let receive = async {
                loop {
                    let frame = wire::read(&mut reader).await?;
                    if frame.stream_id() == 0 {
                        // An Android process opening the accessory again has
                        // discarded all state from the previous session.
                        return Err(invalid("AOA phone session restarted"));
                    }
                    if frame.stream_id() <= hello_id {
                        // A previous host session can leave replies on the USB
                        // pipe. Never let them affect newly opened streams.
                        continue;
                    }
                    link.dispatch(frame).await?;
                }
            };
            let send = async {
                while let Some(frame) = outgoing.recv().await {
                    wire::write(&mut writer, &frame).await?;
                }
                Ok::<_, io::Error>(())
            };
            let _ = tokio::select! {
                () = link.cancel.cancelled() => Ok(()),
                result = receive => result,
                result = send => result,
            };
            link.cancel.cancel();
        });
        mux
    }

    async fn dispatch(&self, frame: Frame) -> io::Result<()> {
        let id = frame.stream_id();
        let state = self.inner.lock().unwrap().streams.get(&id).cloned();
        if let Some(state) = state
            && state.receive(frame).is_err()
        {
            state.cancelled.cancel();
            self.send(Control::new("stream-error", id, json!({})).into())
                .await?;
        }
        Ok(())
    }

    pub async fn query(self: &Arc<Self>, target: &str) -> io::Result<Vec<u8>> {
        let stream = self.open(Kind::Query, json!({ "target": target })).await?;
        stream
            .wait(|progress| {
                progress
                    .peer_fin
                    .then(|| progress.received.drain(..).collect())
            })
            .await
    }

    pub async fn connect(self: &Arc<Self>, authority: &str) -> io::Result<Stream> {
        let stream = self
            .open(
                Kind::Connect,
                json!({ "target": "connect", "authority": authority }),
            )
            .await?;
        let result = tokio::time::timeout(
            std::time::Duration::from_secs(15),
            stream.wait(|progress| progress.opened.then_some(())),
        )
        .await;
        match result {
            Ok(Ok(())) => Ok(stream),
            Ok(Err(error)) => Err(error),
            Err(_) => {
                stream.reset().await;
                Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "AOA CONNECT open timed out",
                ))
            }
        }
    }

    async fn open(self: &Arc<Self>, kind: Kind, fields: serde_json::Value) -> io::Result<Stream> {
        let permit = tokio::select! {
            () = self.cancel.cancelled() => return Err(closed()),
            result = self.send.reserve() => result.map_err(|_| closed())?,
        };
        let mut inner = self.inner.lock().unwrap();
        if inner.streams.len() >= MAX_STREAMS {
            return Err(io::Error::other("AOA connection limit reached"));
        }
        if inner.next_id > MAX_STREAM_ID {
            self.cancel.cancel();
            return Err(closed());
        }
        let id = inner.next_id;
        inner.next_id += 1;
        let state = Arc::new(StreamState {
            kind,
            progress: Mutex::new(Progress {
                opened: false,
                peer_fin: false,
                send_credit: 0,
                receive_credit: if kind == Kind::Connect {
                    WINDOW
                } else {
                    QUERY_LIMIT
                },
                received: VecDeque::new(),
            }),
            changed: Notify::new(),
            cancelled: self.cancel.child_token(),
        });
        inner.streams.insert(id, Arc::clone(&state));
        permit.send(Control::new("stream-open", id, fields).into());
        Ok(Stream {
            id,
            state,
            mux: Arc::clone(self),
        })
    }

    async fn send(&self, frame: Frame) -> io::Result<()> {
        tokio::select! {
            () = self.cancel.cancelled() => Err(closed()),
            result = self.send.send(frame) => result.map_err(|_| closed()),
        }
    }
}

impl StreamState {
    fn receive(&self, frame: Frame) -> io::Result<()> {
        if self.cancelled.is_cancelled() {
            return Ok(());
        }
        let mut progress = self.progress.lock().unwrap();
        match frame {
            Frame::Data { data, .. }
                if self.kind == Kind::Connect && progress.opened && !progress.peer_fin =>
            {
                progress.enqueue(&data)?;
            }
            Frame::Control(control) => match control.kind.as_str() {
                "stream-opened" if self.kind == Kind::Connect && !progress.opened => {
                    progress.opened = true;
                    progress.send_credit = WINDOW;
                }
                "stream-window" if self.kind == Kind::Connect && progress.opened => {
                    let credit = control
                        .fields
                        .get("credit")
                        .and_then(|value| value.as_u64())
                        .filter(|value| (1..=WINDOW as u64).contains(value))
                        .ok_or_else(|| invalid("invalid AOA stream window"))?
                        as usize;
                    if progress.send_credit + credit > WINDOW {
                        return Err(invalid("AOA stream returned excessive credit"));
                    }
                    progress.send_credit += credit;
                }
                "stream-data" if self.kind == Kind::Query && !progress.peer_fin => {
                    let data = STANDARD
                        .decode(&control.payload)
                        .map_err(|_| invalid("invalid AOA response payload"))?;
                    progress.enqueue(&data)?;
                }
                "stream-close"
                    if !progress.peer_fin && (self.kind == Kind::Query || progress.opened) =>
                {
                    progress.peer_fin = true;
                }
                "stream-error" => self.cancelled.cancel(),
                _ => return Err(invalid("invalid AOA stream control")),
            },
            _ => return Err(invalid("unexpected AOA stream data")),
        }
        drop(progress);
        self.changed.notify_waiters();
        Ok(())
    }
}

impl Progress {
    fn enqueue(&mut self, data: &[u8]) -> io::Result<()> {
        if data.is_empty() || data.len() > self.receive_credit {
            return Err(invalid("AOA stream exceeded its receiving window"));
        }
        self.receive_credit -= data.len();
        self.received.extend(data);
        Ok(())
    }
}

impl Stream {
    async fn wait<T>(
        &self,
        mut try_ready: impl FnMut(&mut Progress) -> Option<T>,
    ) -> io::Result<T> {
        loop {
            if self.state.cancelled.is_cancelled() {
                return Err(closed());
            }
            let changed = self.state.changed.notified();
            if let Some(value) = try_ready(&mut self.state.progress.lock().unwrap()) {
                return Ok(value);
            }
            tokio::select! {
                () = self.state.cancelled.cancelled() => return Err(closed()),
                () = changed => {}
            }
        }
    }

    async fn upload(&self, mut read: impl AsyncRead + Unpin) -> io::Result<()> {
        let mut chunk = [0; DATA_SIZE];
        loop {
            let len = read.read(&mut chunk).await?;
            if len == 0 {
                return self.control("stream-close", json!({})).await;
            }
            let mut sent = 0;
            while sent < len {
                let count = self
                    .wait(|progress| {
                        let count = (len - sent).min(progress.send_credit);
                        progress.send_credit -= count;
                        (count > 0).then_some(count)
                    })
                    .await?;
                self.mux
                    .send(Frame::Data {
                        stream_id: self.id,
                        data: chunk[sent..sent + count].to_vec(),
                    })
                    .await?;
                sent += count;
            }
        }
    }

    async fn download(&self, mut write: impl AsyncWrite + Unpin) -> io::Result<()> {
        let mut chunk = [0; DATA_SIZE];
        loop {
            let count = self
                .wait(|progress| {
                    let count = chunk.len().min(progress.received.len());
                    if count == 0 {
                        return progress.peer_fin.then_some(0);
                    }
                    for (slot, byte) in chunk[..count]
                        .iter_mut()
                        .zip(progress.received.drain(..count))
                    {
                        *slot = byte;
                    }
                    Some(count)
                })
                .await?;
            if count == 0 {
                return write.shutdown().await;
            }
            write.write_all(&chunk[..count]).await?;
            self.state.progress.lock().unwrap().receive_credit += count;
            self.control("stream-window", json!({ "credit": count }))
                .await?;
        }
    }

    pub async fn relay(
        &self,
        read: impl AsyncRead + Unpin,
        write: impl AsyncWrite + Unpin,
    ) -> io::Result<()> {
        let result = tokio::select! {
            () = self.state.cancelled.cancelled() => Err(closed()),
            result = async {
                tokio::try_join!(self.upload(read), self.download(write)).map(|_| ())
            } => result,
        };
        if result.is_err() && !self.state.cancelled.is_cancelled() {
            self.reset().await;
        }
        result
    }

    async fn control(&self, kind: &str, fields: serde_json::Value) -> io::Result<()> {
        self.mux
            .send(Control::new(kind, self.id, fields).into())
            .await
    }

    pub async fn reset(&self) {
        self.state.cancelled.cancel();
        let _ = self.control("stream-error", json!({})).await;
    }
}

impl Drop for Stream {
    fn drop(&mut self) {
        self.mux.inner.lock().unwrap().streams.remove(&self.id);
    }
}

fn closed() -> io::Error {
    io::Error::new(io::ErrorKind::ConnectionReset, "AOA stream closed")
}
