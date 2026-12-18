//! Account-bound Rich Presence over Discord's documented local IPC protocol.
//! <https://docs.discord.com/developers/topics/rpc#rpc-over-ipc>

use std::{
   io::{
      self,
      Read,
      Write,
   },
   sync::{
      Arc,
      Mutex,
      PoisonError,
      Weak,
      atomic::{
         AtomicUsize,
         Ordering,
      },
      mpsc::{
         self,
         Receiver,
         RecvTimeoutError,
         SyncSender,
      },
   },
   thread,
   time::{
      Duration,
      Instant,
      SystemTime,
      UNIX_EPOCH,
   },
};

use serde::Deserialize;
use serde_json::{
   Value,
   json,
};

#[cfg(unix)]
type Stream = std::os::unix::net::UnixStream;
#[cfg(windows)]
struct Stream(std::fs::File);

#[cfg(windows)]
impl Read for Stream {
   fn read(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
      use std::os::windows::io::AsRawHandle;
      #[link(name = "kernel32")]
      unsafe extern "system" {
         fn ReadFile(
            file: *mut std::ffi::c_void,
            bytes: *mut u8,
            size: u32,
            read: *mut u32,
            overlapped: *mut std::ffi::c_void,
         ) -> i32;
      }
      if bytes.is_empty() {
         return Ok(0);
      }
      let mut count = 0;
      // SAFETY: the live pipe and writable slice remain valid through this
      // synchronous read.
      let read = unsafe {
         ReadFile(
            self.0.as_raw_handle(),
            bytes.as_mut_ptr(),
            u32::try_from(bytes.len()).unwrap_or(u32::MAX),
            &raw mut count,
            std::ptr::null_mut(),
         )
      };
      if read != 0 {
         return Ok(count as usize);
      }
      let error = io::Error::last_os_error();
      match error.raw_os_error() {
         Some(232) => Err(io::ErrorKind::WouldBlock.into()),
         Some(109) => Ok(0),
         _ => Err(error),
      }
   }
}

#[cfg(windows)]
impl Write for Stream {
   fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
      self.0.write(bytes)
   }
   fn flush(&mut self) -> io::Result<()> {
      self.0.flush()
   }
}

const MAX_FRAME: usize = 65_536;
const FRAME_TIMEOUT: Duration = Duration::from_secs(2);

const SESSION_LIMIT: usize = 16;
static LIVE: AtomicUsize = AtomicUsize::new(0);

/// Reserve before opening IPC. The session owns the slot until its stream
/// closes.
struct Slot(&'static AtomicUsize);

impl Slot {
   fn acquire(count: &'static AtomicUsize) -> Result<Self, String> {
      count
         .try_update(Ordering::Relaxed, Ordering::Relaxed, |n| {
            (n < SESSION_LIMIT).then_some(n + 1)
         })
         .map(|_| Self(count))
         .map_err(|_| "Discord IPC session limit reached".to_owned())
   }
}

impl Drop for Slot {
   fn drop(&mut self) {
      self.0.fetch_sub(1, Ordering::Relaxed);
   }
}

pub struct Session {
   stream: Stream,
   pid:    u32,
   frame:  Frame,
   _slot:  Slot,
}

#[derive(Deserialize)]
struct Reply {
   evt:   Option<String>,
   cmd:   Option<String>,
   nonce: Option<String>,
   data:  Option<ReplyData>,
}

#[derive(Deserialize)]
struct ReplyData {
   user: Option<ReplyUser>,
}

#[derive(Deserialize)]
struct ReplyUser {
   id: String,
}

struct Packet {
   opcode: u32,
   bytes:  Vec<u8>,
}

#[derive(Default)]
struct Frame {
   header: [u8; 8],
   bytes:  Vec<u8>,
   read:   usize,
   until:  Option<Instant>,
}

impl Frame {
   fn poll(&mut self, stream: &mut impl Read, now: Instant) -> Result<Option<Packet>, String> {
      if self.until.is_some_and(|until| now >= until) {
         return Err("Discord IPC timed out".to_owned());
      }
      if self.read < self.header.len() {
         let count = read_available(stream, &mut self.header[self.read..])?;
         if count == 0 {
            return Ok(None);
         }
         self.until.get_or_insert(now + FRAME_TIMEOUT);
         self.read += count;
         if self.read < self.header.len() {
            return Ok(None);
         }
         let length = u32::from_le_bytes(self.header[4..].try_into().map_err(io_error)?) as usize;
         if length > MAX_FRAME {
            return Err("Discord IPC frame is too large".to_owned());
         }
         self.bytes.resize(length, 0);
      }
      let filled = self.read - self.header.len();
      if filled < self.bytes.len() {
         self.read += read_available(stream, &mut self.bytes[filled..])?;
         if self.read < self.header.len() + self.bytes.len() {
            return Ok(None);
         }
      }
      let packet = Packet {
         opcode: u32::from_le_bytes(self.header[..4].try_into().map_err(io_error)?),
         bytes:  std::mem::take(&mut self.bytes),
      };
      *self = Self::default();
      Ok(Some(packet))
   }
}

fn io_error(error: impl std::fmt::Display) -> String {
   error.to_string()
}

fn read_available(stream: &mut impl Read, bytes: &mut [u8]) -> Result<usize, String> {
   match stream.read(bytes) {
      Ok(0) => Err("Discord closed local IPC".to_owned()),
      Ok(count) => Ok(count),
      Err(err)
         if matches!(
            err.kind(),
            io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut | io::ErrorKind::Interrupted
         ) =>
      {
         Ok(0)
      },
      Err(err) => Err(io_error(err)),
   }
}

fn packet(stream: &mut Stream, opcode: u32, payload: &Value) -> Result<(), String> {
   let bytes = serde_json::to_vec(payload).map_err(io_error)?;
   packet_bytes(stream, opcode, &bytes)
}

fn packet_bytes(stream: &mut Stream, opcode: u32, bytes: &[u8]) -> Result<(), String> {
   let length = u32::try_from(bytes.len()).map_err(io_error)?;
   stream.write_all(&opcode.to_le_bytes()).map_err(io_error)?;
   stream.write_all(&length.to_le_bytes()).map_err(io_error)?;
   stream.write_all(bytes).map_err(io_error)
}

fn response(stream: &mut Stream) -> Result<Reply, String> {
   let until = Instant::now() + FRAME_TIMEOUT;
   for _ in 0..8 {
      let mut frame = Frame {
         until: Some(until),
         ..Frame::default()
      };
      let packet = loop {
         if let Some(packet) = frame.poll(stream, Instant::now())? {
            break packet;
         }
         thread::park_timeout(Duration::from_millis(10));
      };
      match packet.opcode {
         3 => packet_bytes(stream, 4, &packet.bytes)?,
         1 => {
            let reply: Reply = serde_json::from_slice(&packet.bytes).map_err(io_error)?;
            if reply.evt.as_deref() == Some("ERROR") {
               return Err("Discord refused the local activity".to_owned());
            }
            return Ok(reply);
         },
         _ => return Err("Discord closed the local activity session".to_owned()),
      }
   }
   Err("too many Discord IPC pings".to_owned())
}

fn activity(pid: u32, value: &Value) -> Value {
   json!({"cmd":"SET_ACTIVITY", "nonce": "sunbird-activity", "args":{"pid":pid,"activity":value}})
}

impl Session {
   fn handshake<G>(
      mut stream: Stream,
      app: u64,
      user: u64,
      slot: Slot,
      acquire: &dyn Fn() -> Result<G, String>,
   ) -> Result<Self, String> {
      #[cfg(unix)]
      stream.set_nonblocking(true).map_err(io_error)?;
      packet(&mut stream, 0, &json!({"v":1,"client_id":app.to_string()}))?;
      let ready = response(&mut stream)?;
      if ready.evt.as_deref() != Some("READY")
         || ready
            .data
            .and_then(|data| data.user)
            .is_none_or(|account| account.id != user.to_string())
      {
         return Err("local IPC belongs to another account".to_owned());
      }
      let pid = std::process::id();
      let start = SystemTime::now()
         .duration_since(UNIX_EPOCH)
         .map_err(io_error)?
         .as_secs();
      let frame = activity(pid, &json!({"type":0,"timestamps":{"start":start}}));
      let bytes = serde_json::to_vec(&frame).map_err(io_error)?;
      {
         let _write = acquire()?;
         packet_bytes(&mut stream, 1, &bytes)?;
      }
      let mut session = Self {
         stream,
         pid,
         frame: Frame::default(),
         _slot: slot,
      };
      let answer = response(&mut session.stream)?;
      if answer.cmd.as_deref() != Some("SET_ACTIVITY")
         || answer.nonce.as_deref() != Some("sunbird-activity")
      {
         return Err("Discord did not confirm the local activity".to_owned());
      }
      Ok(session)
   }

   fn poll(&mut self) -> Result<bool, String> {
      if let Some(packet) = self.frame.poll(&mut self.stream, Instant::now())? {
         match packet.opcode {
            3 => packet_bytes(&mut self.stream, 4, &packet.bytes)?,
            2 => return Ok(false),
            1 | 4 => {},
            _ => return Err("unknown Discord IPC opcode".to_owned()),
         }
      }
      Ok(true)
   }
}

impl Drop for Session {
   fn drop(&mut self) {
      let _ = packet(&mut self.stream, 1, &activity(self.pid, &Value::Null));
   }
}

struct Connection {
   session: Mutex<Option<Session>>,
}

struct Held {
   connection: Arc<Connection>,
}

impl Drop for Held {
   fn drop(&mut self) {
      self
         .connection
         .session
         .lock()
         .unwrap_or_else(PoisonError::into_inner)
         .take();
   }
}

static WORKER: Mutex<Option<SyncSender<Weak<Connection>>>> = Mutex::new(None);

fn run(receiver: &Receiver<Weak<Connection>>) {
   let mut sessions = Vec::<Weak<Connection>>::new();
   loop {
      let next = if sessions.is_empty() {
         receiver.recv().map_err(|_| RecvTimeoutError::Disconnected)
      } else {
         receiver.recv_timeout(Duration::from_millis(20))
      };
      match next {
         Ok(session) => sessions.push(session),
         Err(RecvTimeoutError::Timeout) => {},
         Err(RecvTimeoutError::Disconnected) => return,
      }
      sessions.retain(|session| {
         let Some(held) = session.upgrade() else {
            return false;
         };
         let mut slot = held.session.lock().unwrap_or_else(PoisonError::into_inner);
         if let Some(session) = slot.as_mut() {
            match session.poll() {
               Ok(true) => return true,
               Ok(false) => {},
               Err(_) => log::warn!("local game session ended after an IPC error"),
            }
         }
         slot.take();
         false
      });
   }
}

fn keep(session: Session) -> Result<Box<dyn Send + Sync>, String> {
   #[cfg(unix)]
   session.stream.set_nonblocking(true).map_err(io_error)?;
   let held = Held {
      connection: Arc::new(Connection {
         session: Mutex::new(Some(session)),
      }),
   };
   let mut worker = WORKER.lock().unwrap_or_else(PoisonError::into_inner);
   let sender = if let Some(sender) = worker.as_ref() {
      sender
   } else {
      let (sender, receiver) = mpsc::sync_channel(SESSION_LIMIT);
      thread::Builder::new()
         .name("sunbird-game-sessions".to_owned())
         .spawn(move || run(&receiver))
         .map_err(io_error)?;
      worker.insert(sender)
   };
   sender
      .try_send(Arc::downgrade(&held.connection))
      .map_err(|_| "Discord IPC session worker is busy".to_owned())?;
   Ok(Box::new(held))
}

#[cfg(unix)]
fn ipc_directory(get: impl Fn(&str) -> Option<std::ffi::OsString>) -> std::path::PathBuf {
   ["XDG_RUNTIME_DIR", "TMPDIR", "TMP", "TEMP"]
      .into_iter()
      .filter_map(get)
      .find(|value| !value.is_empty())
      .map_or_else(
         || std::path::PathBuf::from("/tmp"),
         std::path::PathBuf::from,
      )
}

pub fn start<G>(
   app: u64,
   user: u64,
   acquire: &dyn Fn() -> Result<G, String>,
) -> Result<Box<dyn Send + Sync>, String> {
   if app == 0 {
      return Err("application id must be positive".to_owned());
   }
   #[cfg(unix)]
   let directory = ipc_directory(|key| std::env::var_os(key));
   let mut last = "no local Discord IPC socket".to_owned();
   for slot in 0..10 {
      #[cfg(unix)]
      let path = directory.join(format!("discord-ipc-{slot}"));
      #[cfg(windows)]
      let path = std::path::PathBuf::from(format!(r"\\?\pipe\discord-ipc-{slot}"));
      drop(acquire()?);
      let permit = Slot::acquire(&LIVE)?;
      if let Ok(stream) = connect(&path) {
         match Session::handshake(stream, app, user, permit, acquire) {
            Ok(session) => return keep(session),
            Err(err) => last = err,
         }
      }
   }
   Err(last)
}
#[cfg(unix)]
fn connect(path: &std::path::Path) -> io::Result<Stream> {
   #[cfg(target_os = "macos")]
   let stream = Stream::connect(path)?;
   #[cfg(target_os = "macos")]
   let pid = {
      use std::os::fd::AsRawFd;
      let mut pid: libc::pid_t = 0;
      let mut size = u32::try_from(std::mem::size_of_val(&pid)).map_err(io::Error::other)?;
      // SAFETY: getsockopt receives a live socket and a sized output buffer.
      if unsafe {
         libc::getsockopt(
            stream.as_raw_fd(),
            libc::SOL_LOCAL,
            libc::LOCAL_PEERPID,
            (&raw mut pid).cast(),
            &raw mut size,
         )
      } != 0
      {
         return Err(io::Error::last_os_error());
      }
      pid
   };
   #[cfg(target_os = "linux")]
   let stream = {
      use rustix::net::{
         self,
         AddressFamily,
         SocketAddrUnix,
         SocketFlags,
         SocketType,
      };

      // A full Unix accept queue returns EAGAIN immediately, so try the next
      // socket.
      let socket = net::socket_with(
         AddressFamily::UNIX,
         SocketType::STREAM,
         SocketFlags::NONBLOCK | SocketFlags::CLOEXEC,
         None,
      )?;
      net::connect(&socket, &SocketAddrUnix::new(path)?)?;
      Stream::from(socket)
   };
   #[cfg(target_os = "linux")]
   let pid = rustix::net::sockopt::socket_peercred(&stream)?
      .pid
      .as_raw_pid();
   if u32::try_from(pid).ok() != Some(std::process::id()) {
      return Err(io::Error::other("IPC belongs to another Discord process"));
   }
   Ok(stream)
}

#[cfg(windows)]
fn connect(path: &std::path::Path) -> io::Result<Stream> {
   use std::os::windows::io::AsRawHandle;
   #[link(name = "kernel32")]
   unsafe extern "system" {
      fn GetNamedPipeServerProcessId(pipe: *mut std::ffi::c_void, pid: *mut u32) -> i32;
      fn SetNamedPipeHandleState(
         pipe: *mut std::ffi::c_void,
         mode: *const u32,
         count: *const u32,
         timeout: *const u32,
      ) -> i32;
   }
   let stream = std::fs::OpenOptions::new()
      .read(true)
      .write(true)
      .open(path)?;
   let mut pid = 0;
   let mode = 1u32; // PIPE_NOWAIT, idle reads remain WouldBlock.
   // SAFETY: the live file is a named pipe. Every pointer is live or null.
   let ready = unsafe {
      GetNamedPipeServerProcessId(stream.as_raw_handle(), &raw mut pid) != 0
         && SetNamedPipeHandleState(
            stream.as_raw_handle(),
            &raw const mode,
            std::ptr::null(),
            std::ptr::null(),
         ) != 0
   };
   if !ready || pid != std::process::id() {
      return Err(io::Error::other("IPC is not owned by this Discord process"));
   }
   Ok(Stream(stream))
}

#[cfg(all(test, unix))]
mod tests {
   use super::*;

   #[test]
   fn session_limit_counts_live_streams_and_returns_capacity_on_drop() {
      static COUNT: AtomicUsize = AtomicUsize::new(0);
      let mut sessions = Vec::new();
      let mut peers = Vec::new();
      for pid in 0..SESSION_LIMIT {
         let (stream, peer) = Stream::pair().unwrap();
         peers.push(peer);
         sessions.push(Session {
            stream,
            pid: u32::try_from(pid).unwrap(),
            frame: Frame::default(),
            _slot: Slot::acquire(&COUNT).unwrap(),
         });
      }
      assert!(Slot::acquire(&COUNT).is_err());
      sessions.pop();
      let replacement = Slot::acquire(&COUNT).unwrap();
      assert!(Slot::acquire(&COUNT).is_err());
      drop(replacement);
      drop(sessions);
      for peer in &mut peers {
         assert!(read_frame(peer)["args"]["activity"].is_null());
      }
      assert_eq!(COUNT.load(Ordering::Relaxed), 0);
   }

   #[test]
   fn rejects_successful_reads_after_the_deadline() {
      let mut input = &b"frame"[..];
      assert_eq!(
         Frame {
            until: Some(Instant::now()),
            ..Frame::default()
         }
         .poll(&mut input, Instant::now())
         .err()
         .as_deref(),
         Some("Discord IPC timed out")
      );
   }

   #[test]
   fn partial_frames_keep_their_deadline_and_payload() {
      let now = Instant::now();
      let mut frame = Frame::default();
      assert!(frame.poll(&mut &b"\x03\0"[..], now).unwrap().is_none());
      let rest = b"\0\0\x01\0\0\0\xff";
      assert_eq!(
         frame
            .poll(&mut &rest[..], now + FRAME_TIMEOUT)
            .err()
            .as_deref(),
         Some("Discord IPC timed out")
      );
      let mut frame = Frame::default();
      assert!(frame.poll(&mut &b"\x03\0"[..], now).unwrap().is_none());
      let packet = frame.poll(&mut &rest[..], now).unwrap().unwrap();
      assert_eq!(packet.opcode, 3);
      assert_eq!(packet.bytes, [255]);
   }

   #[test]
   fn ipc_directory_uses_discord_precedence_without_changing_the_environment() {
      let keys = ["XDG_RUNTIME_DIR", "TMPDIR", "TMP", "TEMP"];
      for first in 0..keys.len() {
         let path = ipc_directory(|key| {
            keys[first..]
               .contains(&key)
               .then(|| std::ffi::OsString::from(key))
         });
         assert_eq!(path, std::path::PathBuf::from(keys[first]));
      }
      assert_eq!(ipc_directory(|_| None), std::path::PathBuf::from("/tmp"));
      assert_eq!(
         ipc_directory(|_| Some(std::ffi::OsString::new())),
         std::path::PathBuf::from("/tmp")
      );
   }

   #[test]
   fn release_clears_an_incomplete_frame_without_waiting_for_more_bytes() {
      let (client, mut server) = Stream::pair().unwrap();
      server
         .set_read_timeout(Some(Duration::from_secs(1)))
         .unwrap();
      let mut frame = Frame::default();
      assert!(
         frame
            .poll(&mut &b"\x03\0"[..], Instant::now())
            .unwrap()
            .is_none()
      );
      drop(
         keep(Session {
            stream: client,
            _slot: Slot::acquire(&LIVE).unwrap(),
            pid: 123,
            frame,
         })
         .unwrap(),
      );
      assert!(read_frame(&mut server)["args"]["activity"].is_null());
   }

   #[test]
   fn release_clears_before_a_worker_reference_is_dropped() {
      let (client, mut server) = Stream::pair().unwrap();
      server
         .set_read_timeout(Some(Duration::from_secs(1)))
         .unwrap();
      let shared = Arc::new(Connection {
         session: Mutex::new(Some(Session {
            stream: client,
            _slot:  Slot::acquire(&LIVE).unwrap(),
            pid:    123,
            frame:  Frame::default(),
         })),
      });
      let worker = Arc::clone(&shared);
      let resource: Box<dyn Send + Sync> = Box::new(Held { connection: shared });
      drop(resource);
      assert!(read_frame(&mut server)["args"]["activity"].is_null());
      drop(worker);
   }

   #[test]
   fn shared_worker_services_multiple_idle_sessions_and_binary_pings() {
      let mut held = Vec::new();
      let mut peers = Vec::new();
      for pid in [11, 22] {
         let (client, mut server) = Stream::pair().unwrap();
         server
            .set_read_timeout(Some(Duration::from_secs(1)))
            .unwrap();
         held.push(
            keep(Session {
               stream: client,
               _slot: Slot::acquire(&LIVE).unwrap(),
               pid,
               frame: Frame::default(),
            })
            .unwrap(),
         );
         packet_bytes(&mut server, 3, &[0, 255, 17]).unwrap();
         peers.push(server);
      }
      for peer in &mut peers {
         let mut pong = [0; 11];
         peer.read_exact(&mut pong).unwrap();
         assert_eq!(&pong[..4], &4u32.to_le_bytes());
         assert_eq!(&pong[8..], &[0, 255, 17]);
      }
      drop(held);
      for peer in &mut peers {
         assert!(read_frame(peer)["args"]["activity"].is_null());
      }
   }

   fn read_frame(stream: &mut Stream) -> Value {
      let mut header = [0; 8];
      stream.read_exact(&mut header).unwrap();
      let mut bytes = vec![0; u32::from_le_bytes(header[4..].try_into().unwrap()) as usize];
      stream.read_exact(&mut bytes).unwrap();
      serde_json::from_slice(&bytes).unwrap()
   }

   #[test]
   #[cfg(target_os = "linux")]
   fn full_accept_queue_releases_the_pending_slot() {
      use std::os::unix::net::UnixListener;

      static COUNT: AtomicUsize = AtomicUsize::new(0);
      let path = std::env::temp_dir().join(format!("sunbird-backlog-{}", std::process::id()));
      let listener = UnixListener::bind(&path).unwrap();
      rustix::net::listen(&listener, 0).unwrap();
      let _first = connect(&path).unwrap();
      let (tx, rx) = mpsc::channel();
      let worker = thread::spawn(move || {
         let permit = Slot::acquire(&COUNT).unwrap();
         let result = connect(&path);
         drop(permit);
         let _ = tx.send(result);
      });
      let result = rx.recv_timeout(FRAME_TIMEOUT);
      std::fs::remove_file(listener.local_addr().unwrap().as_pathname().unwrap()).unwrap();
      drop(listener);
      worker.join().unwrap();
      assert_eq!(
         result.unwrap().unwrap_err().kind(),
         io::ErrorKind::WouldBlock
      );
      assert_eq!(COUNT.load(Ordering::Relaxed), 0);
   }

   #[test]
   fn revoked_owner_cannot_publish_after_ready() {
      let (client, mut server) = Stream::pair().unwrap();
      packet(
         &mut server,
         1,
         &json!({"evt":"READY","data":{"user":{"id":"11"}}}),
      )
      .unwrap();
      server.shutdown(std::net::Shutdown::Write).unwrap();
      let denied = || Err::<(), _>("revoked".to_owned());
      let result = Session::handshake(client, 123, 11, Slot::acquire(&LIVE).unwrap(), &denied);
      assert_eq!(result.err().as_deref(), Some("revoked"));
      assert_eq!(read_frame(&mut server)["client_id"], "123");
      assert_eq!(
         server.read(&mut [0]).unwrap(),
         0,
         "activity sent after revocation"
      );
   }

   #[test]
   fn refuses_other_accounts_before_setting_activity() {
      let (client, mut server) = Stream::pair().unwrap();
      let worker = std::thread::spawn(move || {
         read_frame(&mut server);
         packet(
            &mut server,
            1,
            &json!({"evt":"READY","data":{"user":{"id":"22"}}}),
         )
         .unwrap();
         let mut byte = [0];
         assert_eq!(server.read(&mut byte).unwrap(), 0);
      });
      assert!(
         Session::handshake(client, 123, 11, Slot::acquire(&LIVE).unwrap(), &|| Ok(())).is_err()
      );
      worker.join().unwrap();
   }

   #[test]
   fn confirmed_session_clears_its_activity_on_drop() {
      let (client, mut server) = Stream::pair().unwrap();
      let worker = std::thread::spawn(move || {
         assert_eq!(read_frame(&mut server)["client_id"], "123");
         packet(
            &mut server,
            1,
            &json!({"evt":"READY","data":{"user":{"id":"11"}}}),
         )
         .unwrap();
         let set = read_frame(&mut server);
         assert_eq!(set["cmd"], "SET_ACTIVITY");
         assert!(
            set["args"]["activity"]["timestamps"]["start"]
               .as_u64()
               .unwrap()
               > 0
         );
         packet(
            &mut server,
            1,
            &json!({"cmd":"SET_ACTIVITY","evt":null,"nonce":"sunbird-activity"}),
         )
         .unwrap();
         let clear = read_frame(&mut server);
         assert_eq!(clear["args"]["pid"], set["args"]["pid"]);
         assert!(clear["args"]["activity"].is_null());
      });
      drop(Session::handshake(client, 123, 11, Slot::acquire(&LIVE).unwrap(), &|| Ok(())).unwrap());
      worker.join().unwrap();
   }

   #[test]
   fn rejects_unconfirmed_activity_and_clears_the_attempt() {
      for answer in [
         json!({"cmd":"SET_ACTIVITY","nonce":"wrong"}),
         json!({"cmd":"SUBSCRIBE","nonce":"sunbird-activity"}),
      ] {
         let (client, mut server) = Stream::pair().unwrap();
         let worker = thread::spawn(move || {
            read_frame(&mut server);
            packet(
               &mut server,
               1,
               &json!({"evt":"READY","data":{"user":{"id":"11"}}}),
            )
            .unwrap();
            read_frame(&mut server);
            packet(&mut server, 1, &answer).unwrap();
            assert!(read_frame(&mut server)["args"]["activity"].is_null());
         });
         assert_eq!(
            Session::handshake(client, 123, 11, Slot::acquire(&LIVE).unwrap(), &|| Ok(()))
               .err()
               .as_deref(),
            Some("Discord did not confirm the local activity")
         );
         worker.join().unwrap();
      }
   }

   #[test]
   fn rejects_oversized_frames_before_reading_the_body() {
      let (mut client, mut server) = Stream::pair().unwrap();
      server.write_all(&1u32.to_le_bytes()).unwrap();
      server
         .write_all(&u32::try_from(MAX_FRAME + 1).unwrap().to_le_bytes())
         .unwrap();
      assert_eq!(
         response(&mut client).err().as_deref(),
         Some("Discord IPC frame is too large")
      );
   }

   #[test]
   fn answers_binary_pings_before_reading_the_response() {
      let (mut client, mut server) = Stream::pair().unwrap();
      let payload = [0, 255, 17];
      packet_bytes(&mut server, 3, &payload).unwrap();
      packet(&mut server, 1, &json!({"evt":"READY"})).unwrap();
      assert_eq!(response(&mut client).unwrap().evt.as_deref(), Some("READY"));
      let mut pong = [0; 11];
      server.read_exact(&mut pong).unwrap();
      assert_eq!(&pong[..4], &4u32.to_le_bytes());
      assert_eq!(&pong[4..8], &3u32.to_le_bytes());
      assert_eq!(&pong[8..], &payload);
   }
}

#[cfg(all(test, windows))]
mod windows_tests {
   use std::{
      ffi::c_void,
      os::windows::io::FromRawHandle,
   };

   #[link(name = "kernel32")]
   unsafe extern "system" {
      fn CreateNamedPipeW(
         name: *const u16,
         access: u32,
         mode: u32,
         instances: u32,
         output: u32,
         input: u32,
         timeout: u32,
         security: *mut c_void,
      ) -> *mut c_void;
      fn ConnectNamedPipe(pipe: *mut c_void, overlapped: *mut c_void) -> i32;
   }

   #[test]
   fn idle_pipe_stays_connected_and_closed_peer_is_eof() {
      use std::os::windows::io::AsRawHandle;

      use super::{
         Read,
         Write,
         connect,
         io,
      };

      let name = format!(r"\\?\pipe\sunbird-ipc-test-{}", std::process::id());
      let wide = name.encode_utf16().chain(Some(0)).collect::<Vec<_>>();
      // SAFETY: name is NUL terminated, null security selects defaults, and the
      // handle is checked.
      let handle =
         unsafe { CreateNamedPipeW(wide.as_ptr(), 3, 1, 1, 4096, 4096, 0, std::ptr::null_mut()) };
      assert_ne!(handle as isize, -1);
      // SAFETY: this test uniquely owns the valid handle returned above.
      let mut server = unsafe { std::fs::File::from_raw_handle(handle) };
      let mut client = connect(std::path::Path::new(&name)).unwrap();
      // SAFETY: the live pipe was created in synchronous, nonblocking mode.
      let connected = unsafe { ConnectNamedPipe(server.as_raw_handle(), std::ptr::null_mut()) };
      assert!(connected != 0 || io::Error::last_os_error().raw_os_error() == Some(535));
      let mut byte = [0];
      assert_eq!(
         client.read(&mut byte).unwrap_err().kind(),
         io::ErrorKind::WouldBlock
      );
      server.write_all(b"x").unwrap();
      assert_eq!(client.read(&mut byte).unwrap(), 1);
      assert_eq!(byte, *b"x");
      drop(server);
      assert_eq!(client.read(&mut byte).unwrap(), 0);
   }
}
