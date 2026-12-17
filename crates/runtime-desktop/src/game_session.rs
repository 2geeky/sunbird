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
      atomic::{
         AtomicBool,
         Ordering,
      },
   },
   thread::{
      self,
      JoinHandle,
   },
   time::{
      Duration,
      Instant,
      SystemTime,
      UNIX_EPOCH,
   },
};

use serde_json::{
   Value,
   json,
};

#[cfg(unix)]
type Stream = std::os::unix::net::UnixStream;
#[cfg(windows)]
type Stream = std::fs::File;

const MAX_FRAME: usize = 65_536;

pub struct Session {
   stream: Stream,
   pid:    u32,
}

fn io_error(error: impl std::fmt::Display) -> String {
   error.to_string()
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

fn waiting(error: &io::Error) -> bool {
   matches!(
      error.kind(),
      io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
   ) || cfg!(windows) && error.raw_os_error() == Some(232)
}

fn read_bytes(stream: &mut Stream, mut bytes: &mut [u8]) -> Result<(), String> {
   let until = Instant::now() + Duration::from_secs(2);
   while !bytes.is_empty() {
      match stream.read(bytes) {
         Ok(0) => return Err("Discord closed local IPC".to_owned()),
         Ok(count) => bytes = &mut bytes[count..],
         Err(err) if waiting(&err) => {
            if Instant::now() >= until {
               return Err("Discord IPC timed out".to_owned());
            }
            std::thread::sleep(Duration::from_millis(10));
         },
         Err(err) => return Err(io_error(err)),
      }
   }
   Ok(())
}

fn response(stream: &mut Stream) -> Result<Value, String> {
   for _ in 0..8 {
      let mut header = [0; 8];
      read_bytes(stream, &mut header)?;
      let opcode = u32::from_le_bytes(header[..4].try_into().map_err(io_error)?);
      let length = u32::from_le_bytes(header[4..].try_into().map_err(io_error)?) as usize;
      if length > MAX_FRAME {
         return Err("Discord IPC frame is too large".to_owned());
      }
      let mut bytes = vec![0; length];
      read_bytes(stream, &mut bytes)?;
      if opcode == 3 {
         packet_bytes(stream, 4, &bytes)?;
         continue;
      }
      let value: Value = serde_json::from_slice(&bytes).map_err(io_error)?;
      match opcode {
         1 if value["evt"] == "ERROR" => {
            return Err("Discord refused the local activity".to_owned());
         },
         1 => return Ok(value),
         _ => return Err("Discord closed the local activity session".to_owned()),
      }
   }
   Err("too many Discord IPC pings".to_owned())
}

fn activity(pid: u32, value: &Value) -> Value {
   json!({"cmd":"SET_ACTIVITY", "nonce": "sunbird-activity", "args":{"pid":pid,"activity":value}})
}

impl Session {
   fn handshake(mut stream: Stream, app: u64, user: u64) -> Result<Self, String> {
      packet(&mut stream, 0, &json!({"v":1,"client_id":app.to_string()}))?;
      let ready = response(&mut stream)?;
      if ready["evt"] != "READY" || ready["data"]["user"]["id"].as_str() != Some(&user.to_string())
      {
         return Err("local IPC belongs to another account".to_owned());
      }
      let pid = std::process::id();
      let start = SystemTime::now()
         .duration_since(UNIX_EPOCH)
         .map_err(io_error)?
         .as_secs();
      packet(
         &mut stream,
         1,
         &activity(pid, &json!({"type":0,"timestamps":{"start":start}})),
      )?;
      let mut session = Self { stream, pid };
      let answer = response(&mut session.stream)?;
      if answer["cmd"] != "SET_ACTIVITY" || answer["nonce"] != "sunbird-activity" {
         return Err("Discord did not confirm the local activity".to_owned());
      }
      Ok(session)
   }
}

impl Drop for Session {
   fn drop(&mut self) {
      let _ = packet(&mut self.stream, 1, &activity(self.pid, &Value::Null));
   }
}

struct Held {
   stop:   Arc<AtomicBool>,
   worker: Option<JoinHandle<()>>,
}

impl Drop for Held {
   fn drop(&mut self) {
      self.stop.store(true, Ordering::Release);
      if let Some(worker) = self.worker.take() {
         let _ = worker.join();
      }
   }
}

fn keep(mut session: Session) -> Result<Box<dyn Send + Sync>, String> {
   let stop = Arc::new(AtomicBool::new(false));
   let stopped = Arc::clone(&stop);
   let worker = thread::Builder::new()
      .name("sunbird-game-session".to_owned())
      .spawn(move || {
         let mut read = || -> Result<(), String> {
            while !stopped.load(Ordering::Acquire) {
               let mut header = [0; 8];
               match session.stream.read(&mut header) {
                  Ok(0) => break,
                  Ok(count) => read_bytes(&mut session.stream, &mut header[count..])?,
                  Err(err) if waiting(&err) => {
                     thread::sleep(Duration::from_millis(20));
                     continue;
                  },
                  Err(err) => return Err(io_error(err)),
               }
               let opcode = u32::from_le_bytes(header[..4].try_into().map_err(io_error)?);
               let length = u32::from_le_bytes(header[4..].try_into().map_err(io_error)?) as usize;
               if length > MAX_FRAME {
                  return Err("Discord IPC frame is too large".to_owned());
               }
               let mut bytes = vec![0; length];
               read_bytes(&mut session.stream, &mut bytes)?;
               match opcode {
                  3 => packet_bytes(&mut session.stream, 4, &bytes)?,
                  2 => break,
                  1 | 4 => {},
                  _ => return Err("unknown Discord IPC opcode".to_owned()),
               }
            }
            Ok(())
         };
         if read().is_err() {
            log::warn!("local game session ended after an IPC error");
         }
         // Session's Drop clears presence before closing this account's socket.
      })
      .map_err(io_error)?;
   Ok(Box::new(Held {
      stop,
      worker: Some(worker),
   }))
}

pub fn start(app: u64, user: u64) -> Result<Box<dyn Send + Sync>, String> {
   if app == 0 {
      return Err("application id must be positive".to_owned());
   }
   let mut last = "no local Discord IPC socket".to_owned();
   for slot in 0..10 {
      #[cfg(unix)]
      let path = std::env::temp_dir().join(format!("discord-ipc-{slot}"));
      #[cfg(windows)]
      let path = std::path::PathBuf::from(format!(r"\\?\pipe\discord-ipc-{slot}"));
      if let Ok(stream) = connect(&path) {
         match Session::handshake(stream, app, user) {
            Ok(session) => return keep(session),
            Err(err) => last = err,
         }
      }
   }
   Err(last)
}

#[cfg(unix)]
fn connect(path: &std::path::Path) -> io::Result<Stream> {
   use std::os::fd::AsRawFd;
   let stream = Stream::connect(path)?;
   stream.set_read_timeout(Some(Duration::from_millis(100)))?;
   stream.set_write_timeout(Some(Duration::from_millis(500)))?;
   let mut pid: libc::pid_t = 0;
   #[cfg(target_os = "macos")]
   {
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
   }
   #[cfg(target_os = "linux")]
   {
      // SAFETY: ucred contains only integer fields, for getsockopt to fill.
      let mut credentials: libc::ucred = unsafe { std::mem::zeroed() };
      let mut size =
         u32::try_from(std::mem::size_of_val(&credentials)).map_err(io::Error::other)?;
      // SAFETY: getsockopt receives a live socket and a sized ucred output
      // buffer.
      if unsafe {
         libc::getsockopt(
            stream.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            (&raw mut credentials).cast(),
            &raw mut size,
         )
      } != 0
      {
         return Err(io::Error::last_os_error());
      }
      pid = credentials.pid;
   }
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
   let mode = 1u32; // PIPE_NOWAIT, bounded reads in read_bytes.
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
   Ok(stream)
}

#[cfg(all(test, unix))]
mod tests {
   use super::*;

   fn read_frame(stream: &mut Stream) -> Value {
      let mut header = [0; 8];
      stream.read_exact(&mut header).unwrap();
      let mut bytes = vec![0; u32::from_le_bytes(header[4..].try_into().unwrap()) as usize];
      stream.read_exact(&mut bytes).unwrap();
      serde_json::from_slice(&bytes).unwrap()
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
      assert!(Session::handshake(client, 123, 11).is_err());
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
            &json!({"cmd":"SET_ACTIVITY","nonce":"sunbird-activity"}),
         )
         .unwrap();
         let clear = read_frame(&mut server);
         assert_eq!(clear["args"]["pid"], set["args"]["pid"]);
         assert!(clear["args"]["activity"].is_null());
      });
      drop(Session::handshake(client, 123, 11).unwrap());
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
            Session::handshake(client, 123, 11).err().as_deref(),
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
      assert_eq!(response(&mut client).unwrap()["evt"], "READY");
      let mut pong = [0; 11];
      server.read_exact(&mut pong).unwrap();
      assert_eq!(&pong[..4], &4u32.to_le_bytes());
      assert_eq!(&pong[4..8], &3u32.to_le_bytes());
      assert_eq!(&pong[8..], &payload);
   }
}
