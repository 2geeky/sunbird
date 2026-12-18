//! Bound both pipe backpressure and playback without a second writer thread.

use std::{
   io::{
      self,
      Write,
   },
   os::fd::AsRawFd,
   process::Child,
   time::{
      Duration,
      Instant,
   },
};

pub fn play(child: &mut Child, wave: &[u8], timeout: Duration) -> io::Result<()> {
   let mut input = child.stdin.take();
   let result = (|| {
      let fd = input
         .as_ref()
         .ok_or_else(|| io::Error::other("missing player input"))?
         .as_raw_fd();
      // SAFETY: input owns the live pipe descriptor throughout both fcntl
      // calls.
      let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
      if flags == -1 || unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) } == -1 {
         return Err(io::Error::last_os_error());
      }
      let until = Instant::now() + timeout;
      let mut remaining = wave;
      loop {
         if let Some(pipe) = input.as_mut() {
            match pipe.write(remaining) {
               Ok(0) if !remaining.is_empty() => return Err(io::ErrorKind::WriteZero.into()),
               Ok(count) => remaining = &remaining[count..],
               Err(error)
                  if matches!(
                     error.kind(),
                     io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
                  ) => {},
               Err(error) => return Err(error),
            }
            if remaining.is_empty() {
               input.take();
            }
         }
         if let Some(status) = child.try_wait()? {
            return if status.success() && remaining.is_empty() {
               Ok(())
            } else {
               Err(io::Error::other(format!("player exited with {status}")))
            };
         }
         if Instant::now() >= until {
            return Err(io::ErrorKind::TimedOut.into());
         }
         std::thread::park_timeout(Duration::from_millis(10));
      }
   })();
   drop(input);
   if result.is_err() {
      let _ = child.kill();
      child.wait()?;
   }
   result
}

#[cfg(test)]
mod tests {
   use std::process::{
      Command,
      Stdio,
   };

   use super::*;

   #[test]
   #[ignore = "subprocess fixture only"]
   fn player_fixture() {
      let mode = std::env::var("SUNBIRD_SOUND_FIXTURE").unwrap();
      if mode != "no-read" {
         io::copy(&mut io::stdin().lock(), &mut io::sink()).unwrap();
      }
      if mode != "success" {
         loop {
            std::thread::park_timeout(Duration::from_secs(60));
         }
      }
   }

   fn child(mode: &str) -> Child {
      Command::new(std::env::current_exe().unwrap())
         .args([
            "--exact",
            "sound_process::tests::player_fixture",
            "--ignored",
            "--nocapture",
         ])
         .env("SUNBIRD_SOUND_FIXTURE", mode)
         .stdin(Stdio::piped())
         .stdout(Stdio::null())
         .stderr(Stdio::null())
         .spawn()
         .unwrap()
   }

   #[test]
   fn backpressure_and_hung_exit_release_the_worker_for_the_next_cue() {
      let (done, finished) = std::sync::mpsc::channel();
      let sender = crate::sound::start_worker(
         move |queue| {
            let mode = if queue { "no-read" } else { "no-exit" };
            let mut stalled = child(mode);
            let pid = stalled.id();
            let result = play(
               &mut stalled,
               &vec![0; 4 * 1024 * 1024],
               Duration::from_millis(250),
            );
            assert_eq!(result.unwrap_err().kind(), io::ErrorKind::TimedOut);
            assert!(stalled.try_wait().unwrap().is_some());
            // SAFETY: signal zero only checks whether this already-reaped
            // fixture still exists.
            assert_eq!(unsafe { libc::kill(i32::try_from(pid).unwrap(), 0) }, -1);
            assert_eq!(io::Error::last_os_error().raw_os_error(), Some(libc::ESRCH));
            let mut next = child("success");
            play(&mut next, b"next cue", Duration::from_secs(2)).unwrap();
            done.send(()).unwrap();
            Ok(())
         },
         1,
      )
      .unwrap();
      sender.send(true).unwrap();
      sender.send(false).unwrap();
      for _ in 0..2 {
         finished.recv_timeout(Duration::from_secs(5)).unwrap();
      }
      drop(sender);
   }
}
