//! Read and hide under Discord's existing store update guard.

use std::sync::OnceLock;

use phoenix_sigs::locate::settings::activity::Update;

static UPDATE: OnceLock<Update> = OnceLock::new();

// The located adapter returns Discord's Vec<Event>. Ownership stays in Discord.
#[repr(C)]
struct Events {
   capacity: usize,
   pointer:  usize,
   length:   usize,
}

impl Events {
   const EMPTY: Self = Self {
      capacity: 0,
      pointer:  8,
      length:   0,
   };
}

#[repr(C)]
struct Vtable {
   drop:  usize,
   size:  usize,
   align: usize,
   once:  usize,
   call:  usize,
}

struct Context<'a, G> {
   update:  &'a Update,
   acquire: &'a dyn Fn() -> Result<G, String>,
   result:  Option<Result<bool, String>>,
}

type Adapter = unsafe extern "C" fn(*mut Events, *mut usize, *mut u8);
type Apply<G> = unsafe extern "C" fn(*const usize, *mut Context<'_, G>, *const Vtable);

unsafe extern "C" fn update<G>(context: *mut Context<'_, G>, state: *mut u8) -> Events {
   // SAFETY: the calibrated dispatcher calls synchronously, once, with its
   // exclusive State borrow. The stack context remains live until it returns.
   let context = unsafe { &mut *context };
   if context.result.is_some() {
      context.result = Some(Err("native activity callback repeated".to_owned()));
      return Events::EMPTY;
   }
   let guard = (context.acquire)();
   let _write = match guard {
      Ok(guard) => guard,
      Err(err) => {
         context.result = Some(Err(err));
         return Events::EMPTY;
      },
   };
   // SAFETY: the native store guard owns State throughout this callback.
   let result = unsafe { shown(state, context.update) };
   let Ok(shown) = result else {
      context.result = Some(result);
      return Events::EMPTY;
   };
   let index = 0u32;
   let hidden = false;
   let mut value = &raw const hidden;
   let mut env = [
      (&raw const index) as usize,
      (&raw mut value) as usize,
      context.update.hide_vtable,
   ];
   let mut events = Events::EMPTY;
   // SAFETY: install wrapped the calibrated native FnMut as an out-first
   // caller. This is the original setter's index and nested closure layout.
   unsafe {
      std::mem::transmute::<usize, Adapter>(context.update.adapter)(
         &raw mut events,
         env.as_mut_ptr(),
         state,
      );
   }
   context.result = Some(Ok(shown));
   events
}

pub fn install(ix: &crate::located::LazyIndex<'_>) {
   match crate::located::ACTIVITY_UPDATE
      .get(ix)
      .and_then(|mut update| {
         update.adapter = crate::sret_wrap(update.adapter)?;
         Ok(update)
      }) {
      Ok(update) => {
         let _ = UPDATE.set(update);
      },
      Err(err) => log::warn!("atomic activity update: {err}"),
   }
}

/// The field values are read only while the native callback owns State.
unsafe fn shown(state: *const u8, update: &Update) -> Result<bool, String> {
   // SAFETY: the locator derives these fields from the native snapshot and
   // visibility mutator. Unknown layouts are refused before installation.
   unsafe {
      let settings = state.add(update.settings);
      match settings.add(update.status).cast::<u64>().read_unaligned() {
         2 => Ok(true),
         0 | 1 => {
            match settings.add(update.shown).read() {
               0 => Ok(false),
               1 | 2 => Ok(true),
               _ => Err("invalid native activity visibility".to_owned()),
            }
         },
         _ => Err("invalid native activity status".to_owned()),
      }
   }
}

pub fn hide<'a>(
   client: usize,
   acquire: &dyn Fn() -> Result<phoenix_runtime::wasm::ActivityWrite<'a>, String>,
) -> Result<bool, String> {
   let update = UPDATE
      .get()
      .ok_or("native activity update is not calibrated for this build")?;
   apply(update, client, acquire)
}

fn apply<G>(
   update: &Update,
   client: usize,
   acquire: &dyn Fn() -> Result<G, String>,
) -> Result<bool, String> {
   let mut context = Context {
      update,
      acquire,
      result: None,
   };
   let vtable = Vtable {
      drop:  0,
      size:  size_of::<Context<'_, G>>(),
      align: align_of::<Context<'_, G>>(),
      once:  self::update::<G> as *const () as usize,
      call:  self::update::<G> as *const () as usize,
   };
   // SAFETY: the located dispatcher accepts &Client and a borrowed FnMut.
   // It owns the native store guard and disposes of the returned event vector.
   unsafe {
      std::mem::transmute::<usize, Apply<G>>(update.apply)(
         &raw const client,
         &raw mut context,
         &raw const vtable,
      );
   }
   context
      .result
      .ok_or("native activity callback did not run")?
}

#[cfg(test)]
mod tests {
   use std::sync::{
      Mutex,
      atomic::{
         AtomicBool,
         Ordering,
      },
   };

   use super::*;

   struct Fixture {
      state: Mutex<[u64; 8]>,
      gate: Option<(
         std::sync::mpsc::SyncSender<()>,
         Mutex<std::sync::mpsc::Receiver<()>>,
      )>,
   }

   unsafe extern "C" fn dispatch(
      client: *const usize,
      context: *mut Context<'_, ()>,
      vtable: *const Vtable,
   ) {
      // SAFETY: apply supplies these pointers and the fixture remains retained.
      unsafe {
         let fixture = &*((*client) as *const Fixture);
         if let Some((started, resume)) = &fixture.gate {
            started.send(()).unwrap();
            resume
               .lock()
               .unwrap()
               .recv_timeout(std::time::Duration::from_secs(2))
               .unwrap();
         }
         let mut state = fixture.state.lock().unwrap();
         let callback: unsafe extern "C" fn(*mut Context<'_, ()>, *mut u8) -> Events =
            std::mem::transmute((*vtable).call);
         let events = callback(context, state.as_mut_ptr().cast());
         drop(state);
         assert_eq!((events.capacity, events.pointer, events.length), (0, 8, 0));
      }
   }

   unsafe extern "C" fn adapter(out: *mut Events, env: *mut usize, state: *mut u8) {
      // SAFETY: these are the original native nested callback layouts.
      unsafe {
         assert_eq!(*(*env as *const u32), 0);
         let option = *env.add(1) as *mut *const bool;
         assert!(!**option);
         *option = std::ptr::null();
         assert_eq!(state as usize % align_of::<u64>(), 0);
         let state = &mut *(state as usize as *mut [u64; 8]);
         state[0] += 1;
         state[2] = 0;
         state[3] = 0;
         out.write(Events::EMPTY);
      }
   }

   fn layout() -> Update {
      Update {
         apply:       dispatch as *const () as usize,
         adapter:     adapter as *const () as usize,
         hide_vtable: 1,
         settings:    8,
         status:      8,
         shown:       16,
      }
   }

   #[test]
   fn current_native_read_and_hide_share_the_update_guard() {
      let update = layout();
      for tag in [0, 1, 2, 3] {
         for value in [0, 1, 2, 3] {
            let mut state = [0; 8];
            state[2] = tag;
            state[3] = value;
            let fixture = Fixture {
               state: Mutex::new(state),
               gate:  None,
            };
            let result = apply(&update, (&raw const fixture) as usize, &|| Ok(()));
            let expected = match (tag, value) {
               (0 | 1, 0) => Some(false),
               (2, _) | (0 | 1, 1 | 2) => Some(true),
               _ => None,
            };
            assert_eq!(result.ok(), expected);
            let state = fixture.state.lock().unwrap();
            assert_eq!(state[0], u64::from(expected.is_some()));
            if expected.is_some() {
               assert_eq!(state[3], 0);
            }
         }
      }
   }

   #[test]
   fn rejects_revocation_without_a_native_write() {
      let fixture = Fixture {
         state: Mutex::new([0; 8]),
         gate:  None,
      };
      let result = apply::<()>(&layout(), (&raw const fixture) as usize, &|| {
         Err("revoked".to_owned())
      });
      assert_eq!(result.unwrap_err(), "revoked");
      assert_eq!(fixture.state.lock().unwrap()[0], 0);
   }

   #[test]
   fn waits_for_current_state_and_rechecks_owner_before_reading() {
      for switched_back in [false, true] {
         let (started, waiting) = std::sync::mpsc::sync_channel(0);
         let (resume, next) = std::sync::mpsc::sync_channel(0);
         let fixture = Fixture {
            state: Mutex::new([0, 0, 0, 1, 0, 0, 0, 0]),
            gate:  Some((started, Mutex::new(next))),
         };
         let live = AtomicBool::new(true);
         std::thread::scope(|scope| {
            let join = scope.spawn(|| {
               apply(&layout(), (&raw const fixture) as usize, &|| {
                  if live.load(Ordering::Acquire) {
                     Ok(())
                  } else {
                     Err("account changed".to_owned())
                  }
               })
            });
            waiting
               .recv_timeout(std::time::Duration::from_secs(2))
               .unwrap();
            live.store(false, Ordering::Release);
            fixture.state.lock().unwrap()[3] = 0;
            if switched_back {
               live.store(true, Ordering::Release);
            }
            resume.send(()).unwrap();
            let result = join.join().unwrap();
            if switched_back {
               assert!(!result.unwrap());
            } else {
               assert!(result.is_err());
            }
         });
         assert_eq!(fixture.state.lock().unwrap()[0], u64::from(switched_back));
      }
   }
}
