//! Discord 本地 IPC 的传输层: 小端的操作码和长度, 后面跟一段 JSON
//!
//! Manages raw `discord-ipc-0..9` named pipes directly so we can drain Discord's replies,
//! broadcast across multiple clients, and cancel stalled handshakes without leaking threads.

use std::{
    fs::{
        File,
        OpenOptions,
    },
    io::{
        self,
        Read,
        Write,
    },
    os::windows::io::AsRawHandle,
    sync::{
        Arc,
        atomic::{
            AtomicBool,
            Ordering,
        },
        mpsc,
    },
    thread,
    time::{
        Duration,
        Instant,
    },
};

use serde_json::{
    Value,
    json,
};
use windows::Win32::{
    Foundation::HANDLE,
    System::{
        IO::CancelIoEx,
        Pipes::PeekNamedPipe,
    },
};

pub const OP_HANDSHAKE: u32 = 0;
pub const OP_FRAME: u32 = 1;
pub const OP_CLOSE: u32 = 2;
pub const OP_PING: u32 = 3;
pub const OP_PONG: u32 = 4;

const HEADER_LEN: usize = 8;
const MAX_FRAME: usize = 1024 * 1024;

pub trait Transport {
    fn write_frame(&mut self, op: u32, payload: &Value) -> io::Result<()>;
    /// 取走已经到达的完整帧, 没有就返回空, 不等待
    fn read_frames(&mut self) -> io::Result<Vec<(u32, Value)>>;
}

pub struct ConnectedPipe<T: Transport> {
    pub pipe_id: u8,
    pub user_id: String,
    pub transport: T,
}

pub enum HandshakeProgress<H, T: Transport> {
    Ready(ConnectedPipe<T>),
    Waiting(H),
    Failed(io::Error),
}

pub trait PendingHandshake: Sized {
    type Transport: Transport;

    fn pipe_id(&self) -> u8;
    fn age(&self, now: Instant) -> Duration;
    fn poll(self, patience: Duration) -> HandshakeProgress<Self, Self::Transport>;
}

pub trait Connector {
    type Transport: Transport;
    type Handshake: PendingHandshake<Transport = Self::Transport>;

    fn start_handshake(&mut self, pipe_id: u8, client_id: &str) -> io::Result<Self::Handshake>;
}

fn encode(op: u32, payload: &Value) -> Vec<u8> {
    let body = payload.to_string().into_bytes();
    let mut frame = Vec::with_capacity(HEADER_LEN + body.len());
    frame.extend_from_slice(&op.to_le_bytes());
    frame.extend_from_slice(&(body.len() as u32).to_le_bytes());
    frame.extend_from_slice(&body);
    frame
}

const fn le_u32(bytes: &[u8]) -> u32 {
    u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]])
}

/// 从缓冲区里取出所有完整的帧, 不完整的留到下次
fn take_frames(incoming: &mut Vec<u8>) -> io::Result<Vec<(u32, Value)>> {
    let mut frames = Vec::new();
    let mut consumed = 0;

    while incoming.len() - consumed >= HEADER_LEN {
        let op = le_u32(&incoming[consumed..]);
        let len = le_u32(&incoming[consumed + 4..]) as usize;
        if len > MAX_FRAME {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("Discord IPC 帧长度异常: {len}"),
            ));
        }
        if incoming.len() - consumed < HEADER_LEN + len {
            break;
        }

        let body = &incoming[consumed + HEADER_LEN..consumed + HEADER_LEN + len];
        // 解析不了的帧按空值处理, 不值得为它断开连接
        frames.push((op, serde_json::from_slice(body).unwrap_or(Value::Null)));
        consumed += HEADER_LEN + len;
    }

    incoming.drain(..consumed);
    Ok(frames)
}

fn read_frame_blocking(pipe: &mut File) -> io::Result<(u32, Value)> {
    let mut header = [0u8; HEADER_LEN];
    pipe.read_exact(&mut header)?;
    let op = le_u32(&header);
    let len = le_u32(&header[4..]) as usize;
    if len > MAX_FRAME {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("Discord IPC 帧长度异常: {len}"),
        ));
    }
    let mut body = vec![0u8; len];
    pipe.read_exact(&mut body)?;
    Ok((op, serde_json::from_slice(&body).unwrap_or(Value::Null)))
}

fn await_ready(pipe: &mut File, cancelled: &AtomicBool) -> io::Result<String> {
    loop {
        if cancelled.load(Ordering::Acquire) {
            return Err(io::Error::new(
                io::ErrorKind::Interrupted,
                "Discord handshake cancelled",
            ));
        }
        match read_frame_blocking(pipe)? {
            (OP_CLOSE, payload) => {
                return Err(io::Error::new(
                    io::ErrorKind::ConnectionRefused,
                    format!("Discord 拒绝了握手: {payload}"),
                ));
            }
            (OP_PING, payload) => {
                pipe.write_all(&encode(OP_PONG, &payload))?;
            }
            (_, payload) if payload.get("evt").and_then(Value::as_str) == Some("ERROR") => {
                return Err(io::Error::new(
                    io::ErrorKind::ConnectionRefused,
                    format!("Discord 握手返回错误: {payload}"),
                ));
            }
            (_, payload) if payload.get("evt").and_then(Value::as_str) == Some("READY") => {
                let user_id = payload
                    .pointer("/data/user/id")
                    .and_then(Value::as_str)
                    .filter(|id| !id.is_empty())
                    .ok_or_else(|| {
                        io::Error::new(io::ErrorKind::InvalidData, "READY missing data.user.id")
                    })?;
                return Ok(user_id.to_owned());
            }
            _ => {}
        }
    }
}

pub struct PipeTransport {
    pipe: File,
    incoming: Vec<u8>,
}

impl PipeTransport {
    fn available(&self) -> io::Result<usize> {
        let mut available = 0u32;
        // Safety: 句柄来自仍然存活的 File, 其余指针要么为空要么指向本地变量
        unsafe {
            PeekNamedPipe(
                HANDLE(self.pipe.as_raw_handle()),
                None,
                0,
                None,
                Some(&raw mut available),
                None,
            )
        }
        .map_err(io::Error::other)?;
        Ok(available as usize)
    }
}

impl Transport for PipeTransport {
    fn write_frame(&mut self, op: u32, payload: &Value) -> io::Result<()> {
        self.pipe.write_all(&encode(op, payload))
    }

    fn read_frames(&mut self) -> io::Result<Vec<(u32, Value)>> {
        let mut frames = Vec::new();
        let mut chunk = [0u8; 4096];
        loop {
            let want = self.available()?.min(chunk.len());
            if want == 0 {
                break;
            }
            let read = self.pipe.read(&mut chunk[..want])?;
            if read == 0 {
                break;
            }
            self.incoming.extend_from_slice(&chunk[..read]);
            frames.extend(take_frames(&mut self.incoming)?);
            if self.incoming.len() > MAX_FRAME + HEADER_LEN {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "Discord IPC 回复堆积过多",
                ));
            }
        }
        Ok(frames)
    }
}

/// Off-loop handshake awaiting Discord's READY frame; cancels blocking reads on drop.
pub struct PipeHandshake {
    pipe: Option<File>,
    answer: mpsc::Receiver<io::Result<String>>,
    cancelled: Arc<AtomicBool>,
    #[cfg(test)]
    worker: Option<thread::JoinHandle<()>>,
    started: Instant,
    pipe_id: u8,
}

impl PipeHandshake {
    fn start(pipe: File, pipe_id: u8, client_id: &str) -> io::Result<Self> {
        let client_id = client_id.to_owned();
        let mut reader = pipe.try_clone()?;
        let (tx, answer) = mpsc::channel();
        let cancelled = Arc::new(AtomicBool::new(false));
        let worker_cancelled = Arc::clone(&cancelled);
        let worker = thread::spawn(move || {
            if worker_cancelled.load(Ordering::Acquire) {
                return;
            }
            let hello = json!({ "v": 1, "client_id": client_id });
            let result = reader
                .write_all(&encode(OP_HANDSHAKE, &hello))
                .and_then(|()| await_ready(&mut reader, &worker_cancelled));
            let _ = tx.send(result);
        });
        #[cfg(not(test))]
        drop(worker);

        Ok(Self {
            pipe: Some(pipe),
            answer,
            cancelled,
            #[cfg(test)]
            worker: Some(worker),
            started: Instant::now(),
            pipe_id,
        })
    }
}

impl PendingHandshake for PipeHandshake {
    type Transport = PipeTransport;

    fn pipe_id(&self) -> u8 {
        self.pipe_id
    }

    fn age(&self, now: Instant) -> Duration {
        now.saturating_duration_since(self.started)
    }

    fn poll(mut self, patience: Duration) -> HandshakeProgress<Self, PipeTransport> {
        match self.answer.recv_timeout(patience) {
            Ok(Ok(user_id)) => self.pipe.take().map_or_else(
                || HandshakeProgress::Failed(io::Error::other("handshake handle already taken")),
                |pipe| {
                    HandshakeProgress::Ready(ConnectedPipe {
                        pipe_id: self.pipe_id,
                        user_id,
                        transport: PipeTransport {
                            pipe,
                            incoming: Vec::new(),
                        },
                    })
                },
            ),
            Ok(Err(e)) => HandshakeProgress::Failed(e),
            Err(mpsc::RecvTimeoutError::Timeout) => HandshakeProgress::Waiting(self),
            Err(mpsc::RecvTimeoutError::Disconnected) => HandshakeProgress::Failed(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "Discord handshake thread exited unexpectedly",
            )),
        }
    }
}

impl Drop for PipeHandshake {
    fn drop(&mut self) {
        self.cancelled.store(true, Ordering::Release);
        if let Some(pipe) = &self.pipe {
            // Cancel the cloned handle's blocking read so abandoned handshakes never leak threads.
            // Retry briefly if the worker was dropped right before entering `read_exact`.
            for _ in 0..4 {
                // Safety: `pipe` is still alive during `drop` and `CancelIoEx` accepts a null
                // OVERLAPPED.
                let _ = unsafe { CancelIoEx(HANDLE(pipe.as_raw_handle()), None) };
                match self.answer.recv_timeout(Duration::from_millis(5)) {
                    Ok(_) | Err(mpsc::RecvTimeoutError::Disconnected) => break,
                    Err(mpsc::RecvTimeoutError::Timeout) => {}
                }
            }
        }
    }
}

#[derive(Debug, Default)]
pub struct PipeConnector;

impl Connector for PipeConnector {
    type Transport = PipeTransport;
    type Handshake = PipeHandshake;

    fn start_handshake(&mut self, pipe_id: u8, client_id: &str) -> io::Result<PipeHandshake> {
        let path = format!(r"\\.\pipe\discord-ipc-{pipe_id}");
        let pipe = OpenOptions::new().read(true).write(true).open(path)?;
        PipeHandshake::start(pipe, pipe_id, client_id)
    }
}

#[cfg(test)]
mod tests {
    use std::os::windows::io::FromRawHandle;

    use windows::{
        Win32::{
            Storage::FileSystem::PIPE_ACCESS_DUPLEX,
            System::Pipes::{
                CreateNamedPipeW,
                PIPE_TYPE_BYTE,
                PIPE_WAIT,
            },
        },
        core::PCWSTR,
    };

    use super::*;

    fn serve_pipe(name: &str) -> (String, File) {
        let path = format!(r"\\.\pipe\inflink-ipc-test-{name}-{}", std::process::id());
        let wide: Vec<u16> = path.encode_utf16().chain(Some(0)).collect();
        // Safety: `wide` is null-terminated and lives across the call
        let handle = unsafe {
            CreateNamedPipeW(
                PCWSTR(wide.as_ptr()),
                PIPE_ACCESS_DUPLEX,
                PIPE_TYPE_BYTE | PIPE_WAIT,
                1,
                4096,
                4096,
                0,
                None,
            )
        };
        assert!(!handle.is_invalid(), "CreateNamedPipeW failed");
        // Safety: `handle` is a newly created valid named-pipe handle
        let server = unsafe { File::from_raw_handle(handle.0) };
        (path, server)
    }

    #[test]
    fn frames_carry_a_little_endian_header() {
        let bytes = encode(OP_FRAME, &json!({"a": 1}));
        assert_eq!(le_u32(&bytes), OP_FRAME);
        assert_eq!(le_u32(&bytes[4..]) as usize, bytes.len() - HEADER_LEN);
        assert_eq!(&bytes[HEADER_LEN..], br#"{"a":1}"#);
    }

    #[test]
    fn a_split_frame_waits_for_the_rest() {
        let encoded = encode(OP_FRAME, &json!({"evt": "READY"}));
        let mut incoming = encoded[..10].to_vec();
        assert_eq!(take_frames(&mut incoming).unwrap(), Vec::new());

        incoming.extend_from_slice(&encoded[10..]);
        assert_eq!(
            take_frames(&mut incoming).unwrap(),
            vec![(OP_FRAME, json!({"evt": "READY"}))]
        );
        assert_eq!(incoming, Vec::<u8>::new());
    }

    #[test]
    fn several_frames_come_out_in_order() {
        let mut incoming = encode(OP_PING, &json!({"a": 1}));
        incoming.extend_from_slice(&encode(OP_FRAME, &json!({"b": 2})));
        let frames = take_frames(&mut incoming).unwrap();
        assert_eq!(
            frames,
            vec![(OP_PING, json!({"a": 1})), (OP_FRAME, json!({"b": 2}))]
        );
    }

    #[test]
    fn an_implausible_length_is_an_error() {
        let mut incoming = OP_FRAME.to_le_bytes().to_vec();
        incoming.extend_from_slice(&u32::MAX.to_le_bytes());
        assert!(take_frames(&mut incoming).is_err());
    }

    #[test]
    fn an_abandoned_handshake_frees_its_thread() {
        let (path, _server) = serve_pipe("silent");
        let pipe = OpenOptions::new()
            .read(true)
            .write(true)
            .open(&path)
            .unwrap();
        let handshake = PipeHandshake::start(pipe, 1, "1").unwrap();
        let HandshakeProgress::Waiting(mut handshake) = handshake.poll(Duration::from_millis(50))
        else {
            panic!("silent pipe must stay waiting");
        };
        let worker = handshake.worker.take().unwrap();
        drop(handshake);

        let deadline = Instant::now() + Duration::from_secs(2);
        while !worker.is_finished() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(10));
        }
        assert!(
            worker.is_finished(),
            "CancelIoEx did not unwind handshake thread"
        );
    }

    #[test]
    fn a_slow_ready_and_pre_ready_ping_both_work() {
        let (path, mut server) = serve_pipe("slow-ping");
        let pipe = OpenOptions::new()
            .read(true)
            .write(true)
            .open(&path)
            .unwrap();
        let handshake = PipeHandshake::start(pipe, 2, "1").unwrap();
        let HandshakeProgress::Waiting(handshake) = handshake.poll(Duration::from_millis(50))
        else {
            panic!("server has not sent READY yet");
        };

        let (op, hello) = read_frame_blocking(&mut server).unwrap();
        assert_eq!(op, OP_HANDSHAKE);
        assert_eq!(hello["client_id"], "1");

        server
            .write_all(&encode(OP_PING, &json!({ "n": 9 })))
            .unwrap();
        server
            .write_all(&encode(
                OP_FRAME,
                &json!({
                    "cmd": "DISPATCH",
                    "evt": "READY",
                    "data": { "user": { "id": "42", "username": "alice", "global_name": "Alice" } }
                }),
            ))
            .unwrap();

        let HandshakeProgress::Ready(connected) = handshake.poll(Duration::from_secs(2)) else {
            panic!("expected READY connection");
        };
        assert_eq!(connected.pipe_id, 2);
        assert_eq!(connected.user_id, "42");

        let (pong_op, pong_body) = read_frame_blocking(&mut server).unwrap();
        assert_eq!(pong_op, OP_PONG);
        assert_eq!(pong_body, json!({ "n": 9 }));
    }

    #[test]
    fn a_handshake_error_frame_fails_immediately() {
        let (path, mut server) = serve_pipe("error-evt");
        let pipe = OpenOptions::new()
            .read(true)
            .write(true)
            .open(&path)
            .unwrap();
        let handshake = PipeHandshake::start(pipe, 3, "1").unwrap();
        let _ = read_frame_blocking(&mut server).unwrap();

        server
            .write_all(&encode(
                OP_FRAME,
                &json!({ "evt": "ERROR", "data": { "code": 4000, "message": "bad client" } }),
            ))
            .unwrap();

        let HandshakeProgress::Failed(err) = handshake.poll(Duration::from_secs(2)) else {
            panic!("ERROR event during handshake must fail immediately");
        };
        assert_eq!(err.kind(), io::ErrorKind::ConnectionRefused);
    }

    #[test]
    fn an_immediately_dropped_handshake_does_not_leak_its_thread() {
        let (path, _server) = serve_pipe("immediate-drop");
        let pipe = OpenOptions::new()
            .read(true)
            .write(true)
            .open(&path)
            .unwrap();
        let mut handshake = PipeHandshake::start(pipe, 4, "1").unwrap();
        let worker = handshake.worker.take().unwrap();
        drop(handshake);

        let deadline = Instant::now() + Duration::from_secs(2);
        while !worker.is_finished() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(10));
        }
        assert!(
            worker.is_finished(),
            "immediately dropped handshake leaked worker thread"
        );
    }
}
