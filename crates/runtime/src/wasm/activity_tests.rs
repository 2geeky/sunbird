use std::sync::atomic::{
   AtomicBool,
   AtomicUsize,
};

use wasmtime::{
   Store,
   component::Component,
};

use super::*;
use crate::wasm::{
   self,
   Choices,
   Exports,
   Lifecycle,
   Source,
};

fn fixture() -> (
   &'static wasm::Host,
   Arc<wasm::Plugin>,
   Arc<Session>,
   Store<Guest>,
) {
   static NEXT: AtomicUsize = AtomicUsize::new(0);
   let dir = std::env::temp_dir().join("sunbird-activity-resource-tests");
   let host = wasm::start(&dir).unwrap();
   let name = format!("activity-resource-{}", NEXT.fetch_add(1, Ordering::Relaxed));
   let manifest = br#"{"enabled":false}"#;
   let mut section = vec![16];
   section.extend_from_slice(b"sunbird:manifest");
   section.extend_from_slice(manifest);
   let mut bytes = b"\0asm\x0d\0\x01\0\0".to_vec();
   bytes.push(u8::try_from(section.len()).unwrap());
   bytes.extend(section);
   let choices = Choices::default();
   let checked = host.check_for_choices(&name, &bytes, &choices).unwrap();
   host.load_checked(
      &name,
      Source::Bytes(bytes.clone().into()),
      &bytes,
      choices,
      checked,
      dir.join(format!("{name}.json")),
   );
   let plugin = host.plugin(&name).unwrap();
   let session = Arc::new(Session::new(
      Arc::clone(&plugin.shared),
      Arc::downgrade(&plugin),
   ));
   let guest = Guest {
      plugin:        Arc::clone(&plugin.shared),
      session:       Arc::downgrade(&session),
      table:         wasmtime::component::ResourceTable::new(),
      holds:         BTreeMap::new(),
      keys:          BTreeMap::new(),
      gif_handler:   false,
      voice_handler: false,
      blocking:      false,
      burst:         Duration::ZERO,
      cpu_at:        Duration::ZERO,
      allowed:       Duration::ZERO,
      refused:       None,
   };
   *wasm::lock(&plugin.state) = Lifecycle::Running {
      session: Arc::clone(&session),
      traps:   0,
   };
   let store = crate::wasm::session::store(&host.engine, guest);
   (host, plugin, session, store)
}

struct Protection(Arc<Mutex<Vec<&'static str>>>, Option<mpsc::Sender<()>>);
impl crate::ActivityProtection for Protection {
   fn account(&self) -> u64 {
      11
   }
   fn current(&self) -> bool {
      FRONT.load(Ordering::Acquire) == 11 && CLIENT_VALID.load(Ordering::Acquire)
   }
}
impl Drop for Protection {
   fn drop(&mut self) {
      lock(&self.0).push("restore");
      if let Some(done) = &self.1 {
         let _ = done.send(());
      }
   }
}
struct Connection {
   events:      Arc<Mutex<Vec<&'static str>>>,
   _protection: Option<Arc<dyn crate::ActivityProtection>>,
}
impl Drop for Connection {
   fn drop(&mut self) {
      lock(&self.events).extend(["clear", "close"]);
   }
}

fn populate(guest: &mut Guest, reverse: bool, reuse: bool) -> Arc<Mutex<Vec<&'static str>>> {
   let events = Arc::new(Mutex::new(Vec::new()));
   let held: Arc<dyn crate::ActivityProtection> = Arc::new(Protection(Arc::clone(&events), None));
   if reuse {
      let slot = guest.table.push(0u8).unwrap();
      guest.table.delete(slot).unwrap();
   }
   let suppression = ActivitySuppression {
      held: Arc::clone(&held),
   };
   let connection = || {
      GameSession {
         _held: Box::new(Connection {
            events:      Arc::clone(&events),
            _protection: Some(Arc::clone(&held)),
         }),
      }
   };
   if reverse {
      guest.table.push(connection()).unwrap();
   }
   guest.table.push(suppression).unwrap();
   guest.table.push(connection()).unwrap();
   if !reverse {
      guest.table.push(connection()).unwrap();
   }
   events
}

#[test]
fn legacy_suppression_refuses_both_values_before_platform_access() {
   let (host, plugin, _, mut store) = fixture();
   for value in [true, false] {
      let result = <Guest as discord_write::Host>::suppress_game_activity(store.data_mut(), value);
      assert_eq!(
         result.err().as_deref(),
         Some("legacy activity suppression cannot verify the source account and current setting")
      );
      assert!(store.data().table.is_empty());
   }
   host.unload(&plugin.shared.name);
}

#[test]
fn guest_resource_destruction_clears_all_sessions_before_last_restore() {
   for reverse in [false, true] {
      for reuse in [false, true] {
         let (host, plugin, session, mut store) = fixture();
         let events = populate(store.data_mut(), reverse, reuse);
         drop(store);
         assert_eq!(*lock(&events), [
            "clear", "close", "clear", "close", "restore"
         ]);
         plugin.stop(Lifecycle::Off);
         drop(session);
         host.unload(&plugin.shared.name);
      }
   }
}

#[test]
fn releasing_suppression_keeps_protection_until_associated_sessions_close() {
   let (host, plugin, _, mut store) = fixture();
   let events = Arc::new(Mutex::new(Vec::new()));
   let held: Arc<dyn crate::ActivityProtection> = Arc::new(Protection(Arc::clone(&events), None));
   let protection = store
      .data_mut()
      .table
      .push(ActivitySuppression {
         held: Arc::clone(&held),
      })
      .unwrap();
   let mut sessions = Vec::new();
   for _ in 0..2 {
      sessions.push(
         store
            .data_mut()
            .table
            .push(GameSession {
               _held: Box::new(Connection {
                  events:      Arc::clone(&events),
                  _protection: Some(Arc::clone(&held)),
               }),
            })
            .unwrap(),
      );
   }
   drop(held);
   <Guest as discord_write::HostActivitySuppression>::drop(store.data_mut(), protection).unwrap();
   assert!(lock(&events).is_empty());
   <Guest as discord_write::HostGameSession>::drop(store.data_mut(), sessions.pop().unwrap())
      .unwrap();
   assert_eq!(*lock(&events), ["clear", "close"]);
   <Guest as discord_write::HostGameSession>::drop(store.data_mut(), sessions.pop().unwrap())
      .unwrap();
   assert_eq!(*lock(&events), [
      "clear", "close", "clear", "close", "restore"
   ]);
   assert!(store.data().table.is_empty());
   host.unload(&plugin.shared.name);
}

#[test]
fn failed_table_insertion_cleans_up_before_restoring_protection() {
   let (host, plugin, _, mut store) = fixture();
   let events = Arc::new(Mutex::new(Vec::new()));
   let held: Arc<dyn crate::ActivityProtection> = Arc::new(Protection(Arc::clone(&events), None));
   store.data_mut().table.set_max_capacity(0);
   assert!(
      store
         .data_mut()
         .table
         .push(GameSession {
            _held: Box::new(Connection {
               events:      Arc::clone(&events),
               _protection: Some(held),
            }),
         })
         .is_err()
   );
   assert_eq!(*lock(&events), ["clear", "close", "restore"]);
   host.unload(&plugin.shared.name);
}

#[test]
#[ignore = "requires SUNBIRD_OFFLINE_COMPONENT with an unchanged component fixture"]
fn unchanged_component_links_instantiates_and_closes_through_trap_teardown() {
   let bytes = std::fs::read(std::env::var_os("SUNBIRD_OFFLINE_COMPONENT").unwrap()).unwrap();
   let (host, plugin, session, mut store) = fixture();
   let component = Component::new(&host.engine, &bytes).unwrap();
   let pre = host.linker.instantiate_pre(&component).unwrap();
   crate::wasm::session::arm(&mut store, Duration::from_secs(10));
   let instance = futures::executor::block_on(pre.instantiate_async(&mut store)).unwrap();
   let exports = Arc::new(Exports::load(&mut store, &pre, &instance).unwrap());
   let events = populate(store.data_mut(), false, true);
   let core =
      b"\0asm\x01\0\0\0\x01\x04\x01\x60\0\0\x03\x02\x01\0\x08\x01\0\x0a\x05\x01\x03\0\0\x0b";
   let mut trap = b"\0asm\x0d\0\x01\0".to_vec();
   trap.extend([1, u8::try_from(core.len()).unwrap()]);
   trap.extend(core);
   trap.extend([2, 4, 1, 0, 0, 0]);
   let trap = Component::new(&host.engine, trap).unwrap();
   let trap = host.linker.instantiate_pre(&trap).unwrap();
   let error = futures::executor::block_on(trap.instantiate_async(&mut store))
      .err()
      .unwrap();
   assert_eq!(
      error.downcast_ref::<wasmtime::Trap>(),
      Some(&wasmtime::Trap::UnreachableCodeReached)
   );
   session.start(crate::wasm::session::Live {
      store,
      instance: exports,
   });
   plugin.trapped_in(&session, &error);
   assert_eq!(*lock(&events), [
      "clear", "close", "clear", "close", "restore"
   ]);
   host.unload(&plugin.shared.name);
}

static CLIENT_VALID: AtomicBool = AtomicBool::new(true);
static FRONT: AtomicU64 = AtomicU64::new(11);
static PUBLISHED: Mutex<Vec<u64>> = Mutex::new(Vec::new());
struct Pending {
   events:    Arc<Mutex<Vec<&'static str>>>,
   started:   mpsc::Sender<()>,
   resume:    mpsc::Receiver<()>,
   completed: Option<mpsc::Sender<()>>,
}
static PENDING: Mutex<Option<Pending>> = Mutex::new(None);
struct Platform;
impl crate::Platform for Platform {
   fn init(&self, _: &rquickjs::Ctx<'_>) -> rquickjs::Result<()> {
      Ok(())
   }
   fn api<'js>(
      &self,
      _: &rquickjs::Ctx<'js>,
      _: &str,
      _: &Permissions,
      _: &rquickjs::Object<'js>,
      _: &rquickjs::Object<'js>,
   ) -> rquickjs::Result<()> {
      Ok(())
   }
   fn unload(&self, _: &rquickjs::Ctx<'_>, _: &str) {}
   fn staff(&self, _: &'static phoenix_hook::image::Image<'static>) {
      panic!("external image")
   }
   fn gateway(&self, _: *mut std::ffi::c_void) {
      panic!("external gateway")
   }
   fn started(&self, _: bool, _: &[String]) {}
   fn refresh(&self) {}
   fn toast(&self, _: &str) {}
   fn notify(&self, _: crate::Notice<'_>) {}
   fn send(
      &self,
      _: &crate::fetch::Request,
   ) -> Result<crate::fetch::Response, crate::fetch::FetchError> {
      panic!("external request")
   }
   fn query(
      &self,
      _: &Path,
      _: &str,
      _: &[String],
   ) -> Result<crate::store::Rows, crate::store::StoreError> {
      panic!("external store")
   }
   fn discord(
      &self,
      _: &str,
      _: &str,
      _: Vec<(String, String)>,
      _: Vec<u8>,
   ) -> Result<crate::fetch::Response, crate::discord::DiscordError> {
      panic!("external Discord")
   }
   fn authorize(&self, _: &Authorization) -> Result<String, crate::discord::DiscordError> {
      panic!("external authorization")
   }
   fn front_account(&self) -> crate::account::FrontAccount {
      match FRONT.load(Ordering::Acquire) {
         0 => crate::account::FrontAccount::NotReady,
         user => crate::account::FrontAccount::User(user),
      }
   }
   fn suppress_game_activity(
      &self,
      _: bool,
   ) -> Result<Arc<dyn crate::ActivityProtection>, crate::discord::DiscordError> {
      panic!("legacy suppression reached the native setting boundary")
   }
   fn suppress_game_activity_for<'a>(
      &self,
      expected: u64,
      acquire: &dyn Fn() -> Result<wasm::ActivityWrite<'a>, String>,
   ) -> Result<Arc<dyn crate::ActivityProtection>, String> {
      let pending = lock(&SUPPRESSION_PENDING).take();
      if let Some(wait) = pending {
         wait.started.send(()).unwrap();
         wait.resume.recv_timeout(Duration::from_secs(2)).unwrap();
      }
      let write = acquire()?;
      if !CLIENT_VALID.load(Ordering::Acquire) {
         return Err("native client changed".to_owned());
      }
      let mut settings = lock(&NATIVE_SETTINGS);
      let value = settings.get_mut(&expected).ok_or("no native setting")?;
      let shown = *value;
      *value = false;
      drop(settings);
      lock(&NATIVE_WRITES).push((expected, false));
      let held = Arc::new(NativeProtection(expected, shown));
      drop(write);
      let completed = lock(&SUPPRESSION_COMPLETED).take();
      if let Some(done) = completed { done.send(()).unwrap(); }
      Ok(held)
   }
   fn start_game_session<'a>(
      &self,
      _: u64,
      user: u64,
      protection: Option<Arc<dyn crate::ActivityProtection>>,
      acquire: &dyn Fn() -> Result<wasm::ActivityWrite<'a>, String>,
   ) -> Result<Box<dyn Send + Sync>, String> {
      let pending = lock(&PENDING).take();
      let events = pending.as_ref().map_or_else(
         || Arc::new(Mutex::new(Vec::new())),
         |wait| Arc::clone(&wait.events),
      );
      let connection = Connection {
         events:      Arc::clone(&events),
         _protection: protection,
      };
      {
         let _write = acquire()?;
         lock(&PUBLISHED).push(user);
         lock(&events).push("set");
      }
      let completed = if let Some(wait) = pending {
         wait.started.send(()).unwrap();
         wait.resume.recv_timeout(Duration::from_secs(3)).unwrap();
         wait.completed
      } else {
         None
      };
      drop(acquire()?);
      if let Some(done) = completed {
         done.send(()).unwrap();
      }
      Ok(Box::new(connection))
   }
}

#[test]
#[ignore = "isolated process: installs a synthetic platform"]
fn protected_import_rejects_switch_and_old_instance_but_unprotected_import_works() {
   crate::set_platform(&Platform);
   let (host, plugin, _, mut store) = fixture();
   let events = Arc::new(Mutex::new(Vec::new()));
   let held = store
      .data_mut()
      .table
      .push(ActivitySuppression {
         held: Arc::new(Protection(events, None)),
      })
      .unwrap();
   let rep = held.rep();
   for (front, valid) in [(22, true), (11, false), (0, true)] {
      FRONT.store(front, Ordering::Release);
      CLIENT_VALID.store(valid, Ordering::Release);
      let result = futures::executor::block_on(store.run_concurrent(async |accessor| {
         <HasSelf<Guest> as discord_write::HostWithStore<Guest>>::start_game_session_protected(
            accessor,
            123,
            Resource::new_borrow(rep),
         )
         .await
      }))
      .unwrap();
      assert!(result.is_err());
      assert!(lock(&PUBLISHED).is_empty());
   }
   FRONT.store(22, Ordering::Release);
   CLIENT_VALID.store(true, Ordering::Release);
   for front in [11, 22] {
      FRONT.store(front, Ordering::Release);
      for value in [true, false] {
         assert!(
            <Guest as discord_write::Host>::suppress_game_activity(store.data_mut(), value)
               .is_err()
         );
      }
   }
   let resource = futures::executor::block_on(store.run_concurrent(async |accessor| {
      <HasSelf<Guest> as discord_write::HostWithStore<Guest>>::start_game_session(accessor, 123)
         .await
   }))
   .unwrap()
   .unwrap();
   assert_eq!(*lock(&PUBLISHED), [22]);
   store.data_mut().table.delete(resource).unwrap();
   plugin.stop(Lifecycle::Off);
   let result = futures::executor::block_on(store.run_concurrent(async |accessor| {
      <HasSelf<Guest> as discord_write::HostWithStore<Guest>>::start_game_session(accessor, 123)
         .await
   }))
   .unwrap();
   assert!(result.is_err());
   assert_eq!(*lock(&PUBLISHED), [22]);
   host.unload(&plugin.shared.name);
}

#[test]
#[ignore = "isolated process: installs a synthetic platform"]
fn cancelled_import_retains_protection_through_unload_and_same_name_replacement() {
   use std::{
      future::Future,
      task::Context,
   };
   crate::set_platform(&Platform);
   for exit in ["unload", "replacement", "cancel"] {
      let (host, plugin, _, mut store) = fixture();
      let events = Arc::new(Mutex::new(Vec::new()));
      let (restored, done) = mpsc::channel();
      let protection = store
         .data_mut()
         .table
         .push(ActivitySuppression {
            held: Arc::new(Protection(Arc::clone(&events), Some(restored))),
         })
         .unwrap();
      let (started, waiting) = mpsc::channel();
      let (resume, acknowledged) = mpsc::channel();
      *lock(&PENDING) = Some(Pending {
         events: Arc::clone(&events),
         started,
         resume: acknowledged,
         completed: None,
      });
      let mut call = Box::pin(store.run_concurrent(async |accessor| {
         <HasSelf<Guest> as discord_write::HostWithStore<Guest>>::start_game_session_protected(
            accessor, 123, protection,
         )
         .await
      }));
      let waker = futures::task::noop_waker();
      assert!(
         call
            .as_mut()
            .poll(&mut Context::from_waker(&waker))
            .is_pending()
      );
      waiting.recv_timeout(Duration::from_secs(2)).unwrap();
      if exit == "replacement" {
         let bytes = plugin.source.read().unwrap();
         let choices = Choices::default();
         let checked = host
            .check_for_choices(&plugin.shared.name, &bytes, &choices)
            .unwrap();
         host.load_checked(
            &plugin.shared.name,
            plugin.source.clone(),
            &bytes,
            choices,
            checked,
            plugin.shared.storage.clone(),
         );
      } else if exit == "unload" {
         plugin.stop(Lifecycle::Off);
      }
      drop(call);
      drop(store);
      assert_eq!(*lock(&events), ["set"]);
      assert!(done.try_recv().is_err());
      resume.send(()).unwrap();
      done.recv_timeout(Duration::from_secs(2)).unwrap();
      assert_eq!(*lock(&events), ["set", "clear", "close", "restore"]);
      host.unload(&plugin.shared.name);
   }
}

#[test]
#[ignore = "isolated process: installs a synthetic platform"]
fn protected_import_cleans_up_failed_insertion_before_last_release() {
   crate::set_platform(&Platform);
   let (host, plugin, _, mut store) = fixture();
   let events = Arc::new(Mutex::new(Vec::new()));
   let protection = store
      .data_mut()
      .table
      .push(ActivitySuppression {
         held: Arc::new(Protection(Arc::clone(&events), None)),
      })
      .unwrap();
   store.data_mut().table.set_max_capacity(1);
   let (started, waiting) = mpsc::channel();
   let (resume, acknowledged) = mpsc::channel();
   *lock(&PENDING) = Some(Pending {
      events: Arc::clone(&events),
      started,
      resume: acknowledged,
      completed: None,
   });
   resume.send(()).unwrap();
   let result = futures::executor::block_on(store.run_concurrent(async |accessor| {
      <HasSelf<Guest> as discord_write::HostWithStore<Guest>>::start_game_session_protected(
         accessor, 123, protection,
      )
      .await
   }))
   .unwrap();
   assert!(result.is_err());
   waiting.recv_timeout(Duration::from_secs(2)).unwrap();
   assert_eq!(*lock(&events), ["set", "clear", "close"]);
   drop(store);
   assert_eq!(*lock(&events), ["set", "clear", "close", "restore"]);
   host.unload(&plugin.shared.name);
}

#[test]
#[ignore = "isolated process: installs a synthetic platform"]
fn protected_import_discards_a_successful_stale_client_result() {
   use std::{
      future::Future,
      task::Context,
   };
   crate::set_platform(&Platform);
   let (host, plugin, _, mut store) = fixture();
   let events = Arc::new(Mutex::new(Vec::new()));
   let protection = store
      .data_mut()
      .table
      .push(ActivitySuppression {
         held: Arc::new(Protection(Arc::clone(&events), None)),
      })
      .unwrap();
   let (started, waiting) = mpsc::channel();
   let (resume, acknowledged) = mpsc::channel();
   let (completed, returned) = mpsc::channel();
   *lock(&PENDING) = Some(Pending {
      events: Arc::clone(&events),
      started,
      resume: acknowledged,
      completed: Some(completed),
   });
   let mut call = Box::pin(store.run_concurrent(async |accessor| {
      <HasSelf<Guest> as discord_write::HostWithStore<Guest>>::start_game_session_protected(
         accessor, 123, protection,
      )
      .await
   }));
   let waker = futures::task::noop_waker();
   assert!(
      call
         .as_mut()
         .poll(&mut Context::from_waker(&waker))
         .is_pending()
   );
   waiting.recv_timeout(Duration::from_secs(2)).unwrap();
   resume.send(()).unwrap();
   returned.recv_timeout(Duration::from_secs(2)).unwrap();
   CLIENT_VALID.store(false, Ordering::Release);
   let result = futures::executor::block_on(call).unwrap();
   assert!(result.is_err());
   assert_eq!(*lock(&events), ["set", "clear", "close"]);
   drop(store);
   assert_eq!(*lock(&events), ["set", "clear", "close", "restore"]);
   host.unload(&plugin.shared.name);
}

#[test]
#[ignore = "isolated process: requires SUNBIRD_OFFLINE_COMPONENT with the API probe"]
fn legacy_wasm_import_returns_a_recoverable_error_without_native_writes() {
   crate::set_platform(&Platform);
   let bytes = std::fs::read(std::env::var_os("SUNBIRD_OFFLINE_COMPONENT").unwrap()).unwrap();
   for front in [11, 22, 11] {
      FRONT.store(front, Ordering::Release);
      let (host, plugin, _, mut store) = fixture();
      let component = Component::new(&host.engine, &bytes).unwrap();
      let pre = host.linker.instantiate_pre(&component).unwrap();
      crate::wasm::session::arm(&mut store, Duration::from_secs(10));
      let instance = futures::executor::block_on(pre.instantiate_async(&mut store)).unwrap();
      let exports = Exports::load(&mut store, &pre, &instance).unwrap();
      let result = futures::executor::block_on(
         store.run_concurrent(async |accessor| exports.lifecycle.call_init(accessor).await),
      )
      .unwrap()
      .unwrap();
      assert_eq!(
         result.err().as_deref(),
         Some("legacy activity suppression cannot verify the source account and current setting")
      );
      assert!(store.data().table.is_empty());
      assert!(lock(&PUBLISHED).is_empty());
      host.unload(&plugin.shared.name);
   }
}

static NATIVE_SETTINGS: Mutex<BTreeMap<u64, bool>> = Mutex::new(BTreeMap::new());
static NATIVE_WRITES: Mutex<Vec<(u64, bool)>> = Mutex::new(Vec::new());
static SUPPRESSION_PENDING: Mutex<Option<Pending>> = Mutex::new(None);

struct NativeProtection(u64, bool);
impl crate::ActivityProtection for NativeProtection {
   fn account(&self) -> u64 {
      self.0
   }
   fn current(&self) -> bool {
      FRONT.load(Ordering::Acquire) == self.0 && CLIENT_VALID.load(Ordering::Acquire)
   }
}
impl Drop for NativeProtection {
   fn drop(&mut self) {
      lock(&NATIVE_SETTINGS).insert(self.0, self.1);
      lock(&NATIVE_WRITES).push((self.0, self.1));
   }
}

#[test]
#[ignore = "isolated process: installs a synthetic platform"]
fn account_bound_suppression_reads_native_state_and_discards_late_results() {
   use std::{
      future::Future,
      task::Context,
   };
   crate::set_platform(&Platform);
   for (a, b) in [(true, false), (false, true)] {
      let (host, plugin, _, mut store) = fixture();
      *lock(&NATIVE_SETTINGS) = BTreeMap::from([(11, a), (22, b)]);
      lock(&NATIVE_WRITES).clear();
      FRONT.store(22, Ordering::Release);
      CLIENT_VALID.store(true, Ordering::Release);
      let result = futures::executor::block_on(store.run_concurrent(async |accessor| {
         <HasSelf<Guest> as discord_write::HostWithStore<Guest>>::suppress_game_activity_for(
            accessor, 11,
         )
         .await
      }))
      .unwrap();
      assert!(result.is_err());
      assert!(lock(&NATIVE_WRITES).is_empty());
      assert_eq!(lock(&NATIVE_SETTINGS).get(&22), Some(&b));
      // Cache access panics in Platform::query, including missing and
      // wrong-owner caches.
      FRONT.store(11, Ordering::Release);
      let resource = futures::executor::block_on(store.run_concurrent(async |accessor| {
         <HasSelf<Guest> as discord_write::HostWithStore<Guest>>::suppress_game_activity_for(
            accessor, 11,
         )
         .await
      }))
      .unwrap()
      .unwrap();
      FRONT.store(22, Ordering::Release);
      store.data_mut().table.delete(resource).unwrap();
      assert_eq!(*lock(&NATIVE_WRITES), [(11, false), (11, a)]);
      assert_eq!(lock(&NATIVE_SETTINGS).get(&22), Some(&b));
      host.unload(&plugin.shared.name);
   }
   for exit in ["switch", "return", "cancel", "client"] {
      let (host, plugin, _, mut store) = fixture();
      FRONT.store(11, Ordering::Release);
      CLIENT_VALID.store(true, Ordering::Release);
      *lock(&NATIVE_SETTINGS) = BTreeMap::from([(11, true), (22, false)]);
      lock(&NATIVE_WRITES).clear();
      let (started, waiting) = mpsc::channel();
      let (resume, next) = mpsc::channel();
      *lock(&SUPPRESSION_PENDING) = Some(Pending {
         events: Arc::new(Mutex::new(Vec::new())),
         started,
         resume: next,
         completed: None,
      });
      let mut call = Box::pin(store.run_concurrent(async |accessor| {
         <HasSelf<Guest> as discord_write::HostWithStore<Guest>>::suppress_game_activity_for(
            accessor, 11,
         )
         .await
      }));
      let waker = futures::task::noop_waker();
      assert!(
         call
            .as_mut()
            .poll(&mut Context::from_waker(&waker))
            .is_pending()
      );
      waiting.recv_timeout(Duration::from_secs(2)).unwrap();
      FRONT.store(22, Ordering::Release);
      lock(&NATIVE_SETTINGS).insert(11, false);
      match exit {
         "return" => FRONT.store(11, Ordering::Release),
         "cancel" => plugin.stop(Lifecycle::Off),
         "client" => {
            FRONT.store(11, Ordering::Release);
            CLIENT_VALID.store(false, Ordering::Release);
         },
         _ => (),
      }
      resume.send(()).unwrap();
      let result = futures::executor::block_on(call).unwrap();
      if exit == "return" {
         store.data_mut().table.delete(result.unwrap()).unwrap();
         assert_eq!(*lock(&NATIVE_WRITES), [(11, false), (11, false)]);
      } else {
         assert!(result.is_err());
         assert!(lock(&NATIVE_WRITES).is_empty());
      }
      assert_eq!(lock(&NATIVE_SETTINGS).get(&22), Some(&false));
      host.unload(&plugin.shared.name);
   }
}

#[test]
#[ignore = "isolated process: requires SUNBIRD_OFFLINE_COMPONENT with the account-bound API probe"]
fn wasm_account_bound_acquisition_and_protected_session_complete_together() {
   crate::set_platform(&Platform);
   let bytes = std::fs::read(std::env::var_os("SUNBIRD_OFFLINE_COMPONENT").unwrap()).unwrap();
   for (front, shown) in [(11, true), (11, false), (22, false)] {
      FRONT.store(front, Ordering::Release);
      CLIENT_VALID.store(true, Ordering::Release);
      *lock(&NATIVE_SETTINGS) = BTreeMap::from([(11, shown), (22, false)]);
      lock(&NATIVE_WRITES).clear();
      lock(&PUBLISHED).clear();
      let (host, plugin, _, mut store) = fixture();
      let component = Component::new(&host.engine, &bytes).unwrap();
      let pre = host.linker.instantiate_pre(&component).unwrap();
      crate::wasm::session::arm(&mut store, Duration::from_secs(10));
      let instance = futures::executor::block_on(pre.instantiate_async(&mut store)).unwrap();
      let exports = Exports::load(&mut store, &pre, &instance).unwrap();
      let result = futures::executor::block_on(
         store.run_concurrent(async |accessor| exports.lifecycle.call_init(accessor).await),
      )
      .unwrap()
      .unwrap();
      if front == 11 {
         result.unwrap();
         assert_eq!(*lock(&NATIVE_WRITES), [(11, false), (11, shown)]);
         assert_eq!(*lock(&PUBLISHED), [11]);
      } else {
         assert_eq!(
            result.unwrap_err(),
            "suppression requires the confirmed front account"
         );
         assert!(lock(&NATIVE_WRITES).is_empty());
         assert!(lock(&PUBLISHED).is_empty());
      }
      assert!(store.data().table.is_empty());
      assert_eq!(lock(&NATIVE_SETTINGS).get(&22), Some(&false));
      host.unload(&plugin.shared.name);
   }
}


static SUPPRESSION_COMPLETED: Mutex<Option<mpsc::Sender<()>>> = Mutex::new(None);

#[test]
#[ignore = "isolated process: installs a synthetic platform"]
fn suppression_revalidates_success_after_await_and_failed_resource_insertion() {
   use std::{future::Future, task::Context};
   crate::set_platform(&Platform);
   for exit in ["switch", "cancel", "client", "table"] {
      let (host, plugin, _, mut store) = fixture();
      FRONT.store(11, Ordering::Release);
      CLIENT_VALID.store(true, Ordering::Release);
      *lock(&NATIVE_SETTINGS) = BTreeMap::from([(11, true), (22, false)]);
      lock(&NATIVE_WRITES).clear();
      if exit == "table" { store.data_mut().table.set_max_capacity(0); }
      let (done, completed) = mpsc::channel();
      *lock(&SUPPRESSION_COMPLETED) = Some(done);
      let mut call = Box::pin(store.run_concurrent(async |accessor| {
         <HasSelf<Guest> as discord_write::HostWithStore<Guest>>::suppress_game_activity_for(accessor, 11).await
      }));
      let waker = futures::task::noop_waker();
      assert!(call.as_mut().poll(&mut Context::from_waker(&waker)).is_pending());
      completed.recv_timeout(Duration::from_secs(2)).unwrap();
      assert_eq!(*lock(&NATIVE_WRITES), [(11, false)]);
      match exit {
         "switch" => FRONT.store(22, Ordering::Release),
         "cancel" => plugin.stop(Lifecycle::Off),
         "client" => CLIENT_VALID.store(false, Ordering::Release),
         _ => (),
      }
      let result = futures::executor::block_on(call).unwrap();
      assert!(result.is_err());
      assert!(store.data().table.is_empty());
      assert_eq!(*lock(&NATIVE_WRITES), [(11, false), (11, true)]);
      assert_eq!(lock(&NATIVE_SETTINGS).get(&22), Some(&false));
      host.unload(&plugin.shared.name);
   }
}
