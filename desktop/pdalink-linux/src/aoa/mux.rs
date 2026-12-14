use std::collections::{HashMap, VecDeque};
use std::future::pending;
use std::io;
use std::pin::pin;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use base64::{Engine, engine::general_purpose::STANDARD};
use serde_json::json;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::sync::{Notify, Semaphore, mpsc, oneshot};
use tokio::time::{Instant, sleep_until, timeout, timeout_at};
use tokio_util::sync::CancellationToken;

use super::wire::{
    self, BundleFrame, BundleMessage, Control, DATA_SIZE, Frame, HostBundleItem, MAX_STREAM_ID,
    MuxLimits, invalid,
};
use super::{DIAL_TIMEOUT, timed_out};

const QUERY_LIMIT: usize = 4096;
const OPEN_TIMEOUT: Duration = Duration::from_secs(15);
// Allow protocols time to send a delayed response after a half-close.
const HALF_CLOSE_TIMEOUT: Duration = Duration::from_secs(60);
// Keep long-lived connections such as SSH open while they are idle without input.
const IDLE_TIMEOUT: Duration = Duration::from_secs(60 * 60);

pub(super) struct Mux {
    inner: Mutex<Inner>,
    send: mpsc::Sender<Frame>,
    bundle_send: mpsc::Sender<Frame>,
    bundle_requests: Mutex<BundleRequests>,
    hello_id: u32,
    queries: Semaphore,
    cancel: CancellationToken,
    limits: MuxLimits,
}

struct BundleRequests {
    next_id: u32,
    pending: Option<BundleRequest>,
}

struct BundleRequest {
    id: u32,
    response: oneshot::Sender<BundleMessage>,
}

struct ClearBundleRequest<'a> {
    requests: &'a Mutex<BundleRequests>,
    id: u32,
}

impl Drop for ClearBundleRequest<'_> {
    fn drop(&mut self) {
        let mut requests = self.requests.lock().unwrap();
        if requests
            .pending
            .as_ref()
            .is_some_and(|pending| pending.id == self.id)
        {
            requests.pending = None;
        }
    }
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
    window: usize,
    progress: Mutex<Progress>,
    changed: Notify,
    cancelled: CancellationToken,
}

struct Progress {
    opened: bool,
    peer_fin: bool,
    last_activity: Instant,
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
        limits: MuxLimits,
    ) -> Arc<Self> {
        // Budget one queued frame per stream across the link (at most 2 MiB of DATA).
        let (send, mut outgoing) = mpsc::channel(limits.max_streams);
        let (bundle_send, mut bundle_outgoing) = mpsc::channel(1);
        let mux = Arc::new(Self {
            inner: Mutex::new(Inner {
                next_id: hello_id + 1,
                streams: HashMap::new(),
            }),
            send,
            bundle_send,
            bundle_requests: Mutex::new(BundleRequests {
                next_id: 1,
                pending: None,
            }),
            hello_id,
            queries: Semaphore::new(1),
            cancel,
            limits,
        });
        let link = Arc::clone(&mux);
        tokio::spawn(async move {
            let (mut reader, mut writer) = tokio::io::split(io);
            let receive = async {
                loop {
                    let frame = wire::read(&mut reader).await?;
                    if let Frame::Bundle(frame) = frame {
                        link.receive_bundle(frame);
                        continue;
                    }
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
                while let Some(frame) = tokio::select! {
                    frame = outgoing.recv() => frame,
                    frame = bundle_outgoing.recv() => frame,
                } {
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

    pub fn max_streams(&self) -> usize {
        self.limits.max_streams
    }

    fn receive_bundle(&self, frame: BundleFrame) {
        if frame.hello_id != self.hello_id {
            return;
        }
        let mut requests = self.bundle_requests.lock().unwrap();
        if requests
            .pending
            .as_ref()
            .is_some_and(|pending| pending.id == frame.request_id)
        {
            let pending = requests.pending.take().unwrap();
            let _ = pending.response.send(frame.message);
        }
    }

    pub async fn read_bundle(
        &self,
        item: HostBundleItem,
        offset: u64,
        length: usize,
    ) -> io::Result<Option<Vec<u8>>> {
        if !(1..=DATA_SIZE).contains(&length) {
            return Err(invalid("invalid AOA bundle request length"));
        }
        let (response, receiver) = oneshot::channel();
        let id = {
            let mut requests = self.bundle_requests.lock().unwrap();
            if requests.pending.is_some() {
                return Err(io::Error::new(
                    io::ErrorKind::WouldBlock,
                    "AOA bundle request in progress",
                ));
            }
            let id = requests.next_id;
            if id > MAX_STREAM_ID {
                return Err(closed());
            }
            requests.next_id += 1;
            requests.pending = Some(BundleRequest { id, response });
            id
        };
        let _clear = ClearBundleRequest {
            requests: &self.bundle_requests,
            id,
        };
        let frame = Frame::Bundle(BundleFrame {
            hello_id: self.hello_id,
            request_id: id,
            message: BundleMessage::Get {
                item,
                offset,
                length,
            },
        });
        let exchange = async {
            self.bundle_send.send(frame).await.map_err(|_| closed())?;
            match receiver.await.map_err(|_| closed())? {
                BundleMessage::Data(data) if data.len() <= length => Ok(Some(data)),
                BundleMessage::End { ok: true } => Ok(None),
                BundleMessage::End { ok: false } => {
                    Err(io::Error::other("phone could not read AOA bundle asset"))
                }
                _ => Err(invalid("invalid AOA bundle response")),
            }
        };
        tokio::select! {
            () = self.cancel.cancelled() => Err(closed()),
            result = timeout(DIAL_TIMEOUT, exchange) => {
                result.map_err(|_| timed_out("AOA bundle request timed out"))?
            }
        }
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
        let _permit = self.queries.acquire().await.map_err(|_| closed())?;
        let stream = self.open(Kind::Query, json!({ "target": target })).await?;
        stream
            .wait(|progress| {
                progress
                    .peer_fin
                    .then(|| progress.received.drain(..).collect())
            })
            .await
    }

    pub async fn connect(
        self: &Arc<Self>,
        authority: &str,
        deadline: Option<Instant>,
    ) -> io::Result<Stream> {
        let open_deadline = Instant::now() + OPEN_TIMEOUT;
        let deadline = deadline.map_or(open_deadline, |deadline| deadline.min(open_deadline));
        let open = self.open(
            Kind::Connect,
            json!({ "target": "connect", "authority": authority }),
        );
        let stream = timeout_at(deadline, open)
            .await
            .map_err(|_| timed_out("AOA CONNECT open timed out"))??;
        match timeout_at(
            deadline,
            stream.wait(|progress| progress.opened.then_some(())),
        )
        .await
        {
            Ok(Ok(())) => Ok(stream),
            Ok(Err(error)) => Err(error),
            Err(_) => {
                stream.reset().await;
                Err(timed_out("AOA CONNECT open timed out"))
            }
        }
    }

    async fn open(self: &Arc<Self>, kind: Kind, fields: serde_json::Value) -> io::Result<Stream> {
        let permit = tokio::select! {
            () = self.cancel.cancelled() => return Err(closed()),
            result = self.send.reserve() => result.map_err(|_| closed())?,
        };
        let mut inner = self.inner.lock().unwrap();
        if inner.streams.len() >= self.limits.max_streams {
            return Err(io::Error::other("AOA connection limit reached"));
        }
        if inner.next_id > MAX_STREAM_ID {
            self.cancel.cancel();
            return Err(closed());
        }
        let id = inner.next_id;
        inner.next_id += 1;
        let window = if kind == Kind::Connect {
            self.limits.window
        } else {
            QUERY_LIMIT
        };
        let state = Arc::new(StreamState {
            kind,
            window,
            progress: Mutex::new(Progress {
                opened: false,
                peer_fin: false,
                last_activity: Instant::now(),
                send_credit: 0,
                receive_credit: window,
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
                    progress.send_credit = self.window;
                }
                "stream-window" if self.kind == Kind::Connect && progress.opened => {
                    let credit = control
                        .fields
                        .get("credit")
                        .and_then(|value| value.as_u64())
                        .filter(|value| (1..=self.window as u64).contains(value))
                        .ok_or_else(|| invalid("invalid AOA stream window"))?
                        as usize;
                    if progress.send_credit + credit > self.window {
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

    async fn upload(&self, mut read: impl AsyncRead + Unpin, fin: &Notify) -> io::Result<()> {
        let mut chunk = [0; DATA_SIZE];
        loop {
            let len = read.read(&mut chunk).await?;
            if len == 0 {
                fin.notify_one();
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
                self.state.progress.lock().unwrap().last_activity = Instant::now();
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
            {
                let mut progress = self.state.progress.lock().unwrap();
                progress.last_activity = Instant::now();
                progress.receive_credit += count;
            }
            self.control("stream-window", json!({ "credit": count }))
                .await?;
        }
    }

    pub async fn relay(
        &self,
        read: impl AsyncRead + Unpin,
        write: impl AsyncWrite + Unpin,
        deadline: Option<Instant>,
    ) -> io::Result<()> {
        let local_fin = Notify::new();
        self.state.progress.lock().unwrap().last_activity = Instant::now();
        let transfer = async {
            let mut both = pin!(async {
                tokio::try_join!(self.upload(read, &local_fin), self.download(write)).map(|_| ())
            });
            let half_closed = async {
                tokio::select! {
                    () = local_fin.notified() => Ok(()),
                    result = self.wait(|progress| progress.peer_fin.then_some(())) => result,
                }
            };
            tokio::select! {
                result = &mut both => result,
                result = half_closed => {
                    result?;
                    timeout(HALF_CLOSE_TIMEOUT, both)
                        .await
                        .map_err(|_| timed_out("AOA stream half-close timed out"))?
                }
            }
        };
        let probe_deadline = async {
            match deadline {
                Some(deadline) => sleep_until(deadline).await,
                None => pending().await,
            }
        };
        let result = tokio::select! {
            () = self.state.cancelled.cancelled() => Err(closed()),
            result = transfer => result,
            () = self.idle() => Err(timed_out("AOA stream idle timed out")),
            () = probe_deadline => Err(timed_out("AOA probe stream timed out")),
        };
        if result.is_err() && !self.state.cancelled.is_cancelled() {
            self.reset().await;
        }
        result
    }

    async fn idle(&self) {
        loop {
            let deadline = self.state.progress.lock().unwrap().last_activity + IDLE_TIMEOUT;
            if Instant::now() >= deadline {
                return;
            }
            sleep_until(deadline).await;
        }
    }

    async fn control(&self, kind: &str, fields: serde_json::Value) -> io::Result<()> {
        self.mux
            .send(Control::new(kind, self.id, fields).into())
            .await
    }

    pub async fn reset(&self) {
        self.state.cancelled.cancel();
        // Keep the listener slot until the reset is queued ahead of any
        // replacement open. If the wire is stuck, discard the session.
        if timeout(DIAL_TIMEOUT, self.control("stream-error", json!({})))
            .await
            .is_err()
        {
            self.mux.cancel.cancel();
        }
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
