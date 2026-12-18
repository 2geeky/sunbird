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
         _protection: None,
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
fn release_after_peer_disconnect_returns_capacity_without_waiting() {
   static COUNT: AtomicUsize = AtomicUsize::new(0);
   let (client, peer) = Stream::pair().unwrap();
   client.set_nonblocking(true).unwrap();
   drop(peer);
   let session = Session {
      stream:      client,
      pid:         123,
      frame:       Frame::default(),
      _slot:       Slot::acquire(&COUNT).unwrap(),
      _protection: None,
   };
   let (done, finished) = mpsc::channel();
   let worker = thread::spawn(move || {
      drop(session);
      done.send(()).unwrap();
   });
   finished.recv_timeout(Duration::from_secs(1)).unwrap();
   worker.join().unwrap();
   assert_eq!(COUNT.load(Ordering::Relaxed), 0);
   drop(Slot::acquire(&COUNT).unwrap());
}

struct ProtectionProbe {
   peer:     Mutex<Stream>,
   released: mpsc::Sender<()>,
}

impl phoenix_runtime::ActivityProtection for ProtectionProbe {
   fn account(&self) -> u64 {
      11
   }
   fn current(&self) -> bool {
      true
   }
}

impl Drop for ProtectionProbe {
   fn drop(&mut self) {
      let peer = self.peer.get_mut().unwrap();
      assert!(read_frame(peer)["args"]["activity"].is_null());
      assert_eq!(
         peer.read(&mut [0]).unwrap(),
         0,
         "restored before connection close"
      );
      self.released.send(()).unwrap();
   }
}

#[test]
fn pending_publication_keeps_protection_until_clear_and_close_on_every_exit() {
   static COUNT: AtomicUsize = AtomicUsize::new(0);
   for outcome in ["confirmed", "rejected", "timeout", "revoked"] {
      let (client, mut server) = Stream::pair().unwrap();
      server
         .set_read_timeout(Some(Duration::from_secs(4)))
         .unwrap();
      let (released, restored) = mpsc::channel();
      let protection: Arc<dyn phoenix_runtime::ActivityProtection> = Arc::new(ProtectionProbe {
         peer: Mutex::new(server.try_clone().unwrap()),
         released,
      });
      let weak = Arc::downgrade(&protection);
      let pending = Arc::clone(&protection);
      let owner = Arc::new(std::sync::atomic::AtomicBool::new(true));
      let live = Arc::clone(&owner);
      let worker = thread::spawn(move || {
         let acquire = || {
            if live.load(Ordering::Acquire) {
               Ok(())
            } else {
               Err("revoked".to_owned())
            }
         };
         let result = Session::handshake(
            client,
            123,
            11,
            Slot::acquire(&COUNT).unwrap(),
            Some(pending),
            &acquire,
         );
         assert_eq!(result.is_ok(), outcome == "confirmed");
         drop(result);
      });
      read_frame(&mut server);
      packet(
         &mut server,
         1,
         &json!({"evt":"READY","data":{"user":{"id":"11"}}}),
      )
      .unwrap();
      assert!(!read_frame(&mut server)["args"]["activity"].is_null());
      drop(protection);
      assert!(
         weak.upgrade().is_some(),
         "restore while publication is pending"
      );
      assert!(restored.try_recv().is_err());
      if outcome == "revoked" {
         owner.store(false, Ordering::Release);
      }
      if outcome != "timeout" {
         let answer = if outcome == "rejected" {
            json!({"evt":"ERROR"})
         } else {
            json!({"cmd":"SET_ACTIVITY","nonce":"sunbird-activity"})
         };
         packet(&mut server, 1, &answer).unwrap();
      }
      restored.recv_timeout(Duration::from_secs(4)).unwrap();
      worker.join().unwrap();
      assert_eq!(COUNT.load(Ordering::Relaxed), 0);
   }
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
         _protection: None,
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
         stream:      client,
         _slot:       Slot::acquire(&LIVE).unwrap(),
         _protection: None,
         pid:         123,
         frame:       Frame::default(),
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
            _protection: None,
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
   let result = Session::handshake(
      client,
      123,
      11,
      Slot::acquire(&LIVE).unwrap(),
      None,
      &denied,
   );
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
      Session::handshake(
         client,
         123,
         11,
         Slot::acquire(&LIVE).unwrap(),
         None,
         &|| Ok(())
      )
      .is_err()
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
   drop(
      Session::handshake(
         client,
         123,
         11,
         Slot::acquire(&LIVE).unwrap(),
         None,
         &|| Ok(()),
      )
      .unwrap(),
   );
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
         Session::handshake(
            client,
            123,
            11,
            Slot::acquire(&LIVE).unwrap(),
            None,
            &|| Ok(())
         )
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
