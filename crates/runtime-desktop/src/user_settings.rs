//! Discord's own user settings update,
//! [`phoenix_sigs::locate::settings::user_settings_set`], used to turn the
//! account's switches on and off locally instead of sending a raw
//! settings-proto request.

use std::{
   collections::HashMap,
   ffi::c_void,
   sync::{
      Arc,
      LazyLock,
      Mutex,
      OnceLock,
      PoisonError,
      Weak,
   },
};

use phoenix_runtime::{
   ActivityProtection,
   account::FrontAccount,
   discord::DiscordError,
};

/// `status.show_current_game`'s dotted key in Discord's settings handler.
pub const GAME_ACTIVITY: &str = "status.show_current_game";

/// The tagged value Discord's settings handler takes for a bool setting.
const BOOL_TAG: u64 = 0x8000_0000_0000_0001;

/// The handler's return buffer, a `Result` Discord writes in its first word.
/// Its error enum uses discriminants 0..=0x20, so `Ok(())` is the niche value
/// `0xFFFFFFFF`.
const RESULT_SIZE: usize = 0x80;

/// A bool setting value as Discord's `ops/settings.rs` handler reads it.
#[repr(C)]
struct BoolValue {
   tag:   u64,
   value: u64,
}

/// The located setter, callable x86-style through an arm64 `sret` thunk.
static SETTER: OnceLock<usize> = OnceLock::new();

type SetFn = unsafe extern "C" fn(
   out: *mut u8,
   client: *const c_void,
   key: *const u8,
   key_len: usize,
   value: *const BoolValue,
) -> *mut u8;

pub fn install(ix: &crate::located::LazyIndex<'_>) {
   match crate::located::USER_SETTINGS_SET.get(ix) {
      Ok(func) => {
         match crate::sret_wrap(func) {
            Ok(call) => {
               let _ = SETTER.set(call);
               crate::activity_update::install(ix);
            },
            Err(err) => log::warn!("user settings set: {err}"),
         }
      },
      Err(err) => log::warn!("user settings set: {err}"),
   }
}

/// Turns switch `key` on or off for the account in front through Discord's
/// own settings update, which validates the setting, updates local state and
/// schedules Discord's settings save. A key that names no switch is refused.
pub fn set_switch(key: &str, on: bool) -> Result<(), DiscordError> {
   let client = crate::clients::for_front().ok_or(DiscordError::NoSession)?;
   set_switch_unless_suppressed(client, key, on)
}

fn set_switch_unless_suppressed(client: usize, key: &str, on: bool) -> Result<(), DiscordError> {
   if key != GAME_ACTIVITY {
      return set_switch_for(client, key, on);
   }
   let mut activity = ACTIVITY.lock().unwrap_or_else(PoisonError::into_inner);
   if on && matches!(activity.get(&client), Some(Activity::Held { .. })) {
      return Err(DiscordError::SettingRefused {
         setting: key.to_owned(),
      });
   }
   set_switch_for(client, key, on)?;
   if let Some(Activity::Held { restore, .. }) = activity.get_mut(&client) {
      *restore = false;
   } else if on {
      activity.remove(&client);
   } else {
      activity.insert(client, Activity::Disabled);
   }
   drop(activity);
   Ok(())
}

fn set_switch_for(client: usize, key: &str, on: bool) -> Result<(), DiscordError> {
   let setter = *SETTER.get().ok_or(DiscordError::NotInBuild {
      what: "Discord's user settings setter",
   })?;
   let handle = client;
   let value = BoolValue {
      tag:   BOOL_TAG,
      value: u64::from(on),
   };
   let mut out = [0u8; RESULT_SIZE];
   // SAFETY: `setter` is the located `ops/settings.rs` handler, wrapped as
   // x86-style sret on arm64; `handle` is one of the client `Arc`s kept alive
   // by `clients`, passed as the one-word `&Client` handle Discord's callers
   // use; and `key` and `value` outlive the call.
   let _ = unsafe {
      std::mem::transmute::<usize, SetFn>(setter)(
         out.as_mut_ptr(),
         (&raw const handle).cast(),
         key.as_ptr(),
         key.len(),
         &raw const value,
      )
   };
   let status = u32::from_ne_bytes([out[0], out[1], out[2], out[3]]);
   if status == u32::MAX {
      Ok(())
   } else {
      Err(DiscordError::SettingRefused {
         setting: key.to_owned(),
      })
   }
}

struct Suppression {
   client: usize,
}

impl Drop for Suppression {
   fn drop(&mut self) {
      let mut activity = ACTIVITY.lock().unwrap_or_else(PoisonError::into_inner);
      let Some(Activity::Held { holder, restore }) = activity.get(&self.client) else {
         return;
      };
      if !std::ptr::eq(holder.as_ptr(), self) {
         return;
      }
      let restore = *restore;
      let result = set_switch_for(self.client, GAME_ACTIVITY, restore);
      if restore && result.is_ok() {
         activity.remove(&self.client);
      } else {
         // A failed restore leaves the last successful hide in effect.
         activity.insert(self.client, Activity::Disabled);
      }
      drop(activity);
      if let Err(err) = result {
         log::error!("restore game activity: {err}");
      }
   }
}

enum Activity {
   Disabled,
   Held {
      holder:  Weak<Suppression>,
      restore: bool,
   },
}

// clients::keep retains client identities for this process's lifetime.
static ACTIVITY: LazyLock<Mutex<HashMap<usize, Activity>>> =
   LazyLock::new(|| Mutex::new(HashMap::new()));

struct Protection {
   user:   u64,
   client: usize,
   _held:  Box<dyn Send + Sync>,
}

impl ActivityProtection for Protection {
   fn account(&self) -> u64 {
      self.user
   }

   fn current(&self) -> bool {
      phoenix_runtime::platform().is_some_and(|platform| {
         platform.front_account() == FrontAccount::User(self.user)
      }) && crate::clients::for_user(self.user) == Some(self.client)
   }
}

pub fn suppress<'a>(
   expected: u64,
   acquire: &dyn Fn() -> Result<phoenix_runtime::wasm::ActivityWrite<'a>, String>,
) -> Result<Arc<dyn ActivityProtection>, String> {
   let client = crate::clients::for_user(expected).ok_or("no retained native client")?;
   let check = || {
      if phoenix_runtime::platform().map(phoenix_runtime::Platform::front_account)
         != Some(FrontAccount::User(expected))
         || crate::clients::for_user(expected) != Some(client)
      {
         return Err("account or native client changed before suppression".to_owned());
      }
      acquire()
   };
   let held = suppress_with(client, &check, || {
      crate::activity_update::hide(client, &check)
   })?;
   Ok(Arc::new(Protection {
      user: expected,
      client,
      _held: held,
   }))
}

fn suppress_with<G>(
   client: usize,
   check: &dyn Fn() -> Result<G, String>,
   hide: impl FnOnce() -> Result<bool, String>,
) -> Result<Box<dyn Send + Sync>, String> {
   let mut activity = ACTIVITY.lock().unwrap_or_else(PoisonError::into_inner);
   let restore = match activity.get(&client) {
      Some(Activity::Held { holder, restore }) => {
         if let Some(value) = holder.upgrade() {
            let _write = check()?;
            return Ok(Box::new(value));
         }
         // The last holder's destructor may still be waiting for this lock.
         Some(*restore)
      },
      Some(Activity::Disabled) => Some(false),
      None => None,
   };
   // Native reads and mutation share Discord's update guard. No snapshot
   // survives an unlocked interval or a completed suppression cycle.
   let shown = hide()?;
   let value = Arc::new(Suppression { client });
   activity.insert(client, Activity::Held {
      holder:  Arc::downgrade(&value),
      restore: restore.unwrap_or(shown),
   });
   drop(activity);
   Ok(Box::new(value))
}

#[cfg(test)]
fn suppress_for(client: usize, restore: bool) -> Result<Box<dyn Send + Sync>, String> {
   suppress_with(client, &|| Ok(()), || {
      set_switch_for(client, GAME_ACTIVITY, false).map_err(|err| err.to_string())?;
      Ok(restore)
   })
}

#[cfg(test)]
mod tests {
   use super::*;

   static WRITES: Mutex<Vec<(usize, bool)>> = Mutex::new(Vec::new());
   static ATTEMPTS: Mutex<Vec<(usize, bool)>> = Mutex::new(Vec::new());
   static FAIL_NEXT: Mutex<Option<(usize, bool)>> = Mutex::new(None);

   unsafe extern "C" fn record(
      out: *mut u8,
      client: *const c_void,
      _key: *const u8,
      _len: usize,
      value: *const BoolValue,
   ) -> *mut u8 {
      // SAFETY: set_switch_for supplies live, aligned arguments for this ABI.
      unsafe {
         let write = (*client.cast::<usize>(), (*value).value != 0);
         ATTEMPTS
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(write);
         let mut failure = FAIL_NEXT.lock().unwrap_or_else(PoisonError::into_inner);
         let failed = *failure == Some(write);
         if failed {
            *failure = None;
         }
         drop(failure);
         if !failed {
            WRITES
               .lock()
               .unwrap_or_else(PoisonError::into_inner)
               .push(write);
         }
         out.cast::<u32>()
            .write_unaligned(if failed { 0 } else { u32::MAX });
      }
      out
   }

   #[test]
   fn restores_only_the_last_holder_and_original_account() {
      SETTER.set(record as *const () as usize).unwrap();
      assert!(ACTIVITY.lock().unwrap().is_empty());
      assert!(WRITES.lock().unwrap().is_empty());
      restores_original_client();
      preserves_idle_disables();
      shares_concurrent_holders();
      inherits_retiring_holder();
      retains_protection_after_failures();
      {
         let activity = ACTIVITY.lock().unwrap();
         assert_eq!(activity.len(), 8);
         for client in [11, 22, 33, 55, 56, 77, 88, 99] {
            assert!(matches!(activity.get(&client), Some(Activity::Disabled)));
         }
         drop(activity);
      }
      for client in [11, 22, 33, 55, 56, 77, 88, 99] {
         set_switch_unless_suppressed(client, GAME_ACTIVITY, true).unwrap();
      }
      assert!(ACTIVITY.lock().unwrap().is_empty());
      uses_fresh_native_values_for_repeated_cycles();
      assert!(ACTIVITY.lock().unwrap().is_empty());
   }

   fn uses_fresh_native_values_for_repeated_cycles() {
      for shown in [true, false, true] {
         WRITES.lock().unwrap().clear();
         ATTEMPTS.lock().unwrap().clear();
         let first = suppress_with(111, &|| Ok(()), || {
            set_switch_for(111, GAME_ACTIVITY, false).unwrap();
            Ok(shown)
         })
         .unwrap();
         let second = suppress_with(111, &|| Ok(()), || panic!("shared holder reread")).unwrap();
         drop(first);
         assert_eq!(*ATTEMPTS.lock().unwrap(), [(111, false)]);
         drop(second);
         assert_eq!(*ATTEMPTS.lock().unwrap(), [(111, false), (111, shown)]);
         assert_eq!(*WRITES.lock().unwrap(), [(111, false), (111, shown)]);
         set_switch_unless_suppressed(111, GAME_ACTIVITY, true).unwrap();
      }
      let failed = suppress_with(111, &|| Ok(()), || Err("native read refused".to_owned()));
      assert!(failed.is_err());
      assert!(!ACTIVITY.lock().unwrap().contains_key(&111));
   }

   fn restores_original_client() {
      let first = suppress_for(11, true).unwrap();
      let second = suppress_for(11, false).unwrap();
      let other = suppress_for(22, false).unwrap();
      assert!(set_switch_unless_suppressed(11, GAME_ACTIVITY, true).is_err());
      assert!(set_switch_unless_suppressed(11, "status.show_current_game", false).is_ok());
      assert!(set_switch_unless_suppressed(22, "other", true).is_ok());
      assert!(set_switch_unless_suppressed(44, GAME_ACTIVITY, true).is_ok());
      drop(first);
      assert_eq!(*WRITES.lock().unwrap(), [
         (11, false),
         (22, false),
         (11, false),
         (22, true),
         (44, true)
      ]);
      drop(other);
      assert_eq!(*WRITES.lock().unwrap(), [
         (11, false),
         (22, false),
         (11, false),
         (22, true),
         (44, true),
         (22, false)
      ]);
      drop(second);
      assert_eq!(*WRITES.lock().unwrap(), [
         (11, false),
         (22, false),
         (11, false),
         (22, true),
         (44, true),
         (22, false),
         (11, false)
      ]);
      let held = suppress_for(33, false).unwrap();
      let nested = suppress_for(33, true).unwrap();
      drop(held);
      assert_eq!(WRITES.lock().unwrap().last(), Some(&(33, false)));
      drop(nested);
      assert_eq!(&WRITES.lock().unwrap()[7..], [(33, false), (33, false)]);
      let original = suppress_for(44, true).unwrap();
      assert!(set_switch_unless_suppressed(44, "other", false).is_ok());
      drop(original);
      assert_eq!(WRITES.lock().unwrap().last(), Some(&(44, true)));
      {
         let activity = ACTIVITY.lock().unwrap();
         assert_eq!(activity.len(), 3);
         for client in [11, 22, 33] {
            assert!(matches!(activity.get(&client), Some(Activity::Disabled)));
         }
         drop(activity);
      }
   }

   fn preserves_idle_disables() {
      assert!(!ACTIVITY.lock().unwrap().contains_key(&55));
      assert!(!ACTIVITY.lock().unwrap().contains_key(&56));
      let start = WRITES.lock().unwrap().len();
      set_switch_unless_suppressed(55, GAME_ACTIVITY, false).unwrap();
      drop(suppress_for(55, true).unwrap());
      assert_eq!(&WRITES.lock().unwrap()[start..], [
         (55, false),
         (55, false),
         (55, false)
      ]);
      drop(suppress_for(55, true).unwrap());
      assert_eq!(&WRITES.lock().unwrap()[start..], [
         (55, false),
         (55, false),
         (55, false),
         (55, false),
         (55, false)
      ]);
      set_switch_unless_suppressed(55, GAME_ACTIVITY, true).unwrap();
      drop(suppress_for(55, true).unwrap());
      assert_eq!(WRITES.lock().unwrap().last(), Some(&(55, true)));
      drop(suppress_for(55, false).unwrap());
      assert_eq!(WRITES.lock().unwrap().last(), Some(&(55, false)));
      let start = WRITES.lock().unwrap().len();
      drop(suppress_for(56, false).unwrap());
      drop(suppress_for(56, true).unwrap());
      assert_eq!(&WRITES.lock().unwrap()[start..], [
         (56, false),
         (56, false),
         (56, false),
         (56, false)
      ]);
   }

   fn shares_concurrent_holders() {
      let (done_tx, done_rx) = std::sync::mpsc::channel();
      let worker = std::thread::spawn(move || {
         for (case, (reverse, disabled)) in [(false, false), (true, false), (false, true), (true, true)].into_iter().enumerate() {
            let client = 660 + case;
            assert!(!ACTIVITY.lock().unwrap().contains_key(&client));
            let start = WRITES.lock().unwrap().len();
            let attempts = ATTEMPTS.lock().unwrap().len();
            let (ready_tx, ready_rx) = std::sync::mpsc::channel();
            let (release_tx, release_rx) = std::sync::mpsc::channel();
            let first = suppress_for(client, true).unwrap();
            let thread = std::thread::spawn(move || {
               let second = suppress_for(client, false).unwrap();
               ready_tx.send(()).unwrap();
               release_rx.recv_timeout(std::time::Duration::from_secs(2)).unwrap();
               drop(second);
            });
            ready_rx.recv_timeout(std::time::Duration::from_secs(2)).unwrap();
            if disabled {
               set_switch_unless_suppressed(client, GAME_ACTIVITY, false).unwrap();
            }
            assert!(set_switch_unless_suppressed(client, GAME_ACTIVITY, true).is_err());
            let writes = WRITES.lock().unwrap().len();
            if reverse {
               release_tx.send(()).unwrap();
               thread.join().unwrap();
               assert_eq!(WRITES.lock().unwrap().len(), writes);
               drop(first);
            } else {
               drop(first);
               assert_eq!(WRITES.lock().unwrap().len(), writes);
               release_tx.send(()).unwrap();
               thread.join().unwrap();
            }
            let mut expected = vec![(client, false)];
            if disabled {
               expected.push((client, false));
            }
            expected.push((client, !disabled));
            assert_eq!(&WRITES.lock().unwrap()[start..], expected);
            assert_eq!(&ATTEMPTS.lock().unwrap()[attempts..], expected);
            if disabled {
               let start = WRITES.lock().unwrap().len();
               let attempts = ATTEMPTS.lock().unwrap().len();
               drop(suppress_for(client, true).unwrap());
               assert_eq!(&WRITES.lock().unwrap()[start..], [(client, false), (client, false)]);
               assert_eq!(&ATTEMPTS.lock().unwrap()[attempts..], [(client, false), (client, false)]);
               set_switch_unless_suppressed(client, GAME_ACTIVITY, true).unwrap();
            }
            assert!(!ACTIVITY.lock().unwrap().contains_key(&client));
         }
         done_tx.send(()).unwrap();
      });
      // Keep a deadlocked acquisition or destructor from hanging the test
      // runner.
      done_rx
         .recv_timeout(std::time::Duration::from_secs(5))
         .unwrap();
      worker.join().unwrap();
   }

   fn inherits_retiring_holder() {
      assert!(!ACTIVITY.lock().unwrap().contains_key(&77));
      // Model an expired Weak while the old destructor has not taken the lock.
      for restore in [false, true] {
         let mut replacement = None;
         let old = Arc::new_cyclic(|holder| {
            ACTIVITY.lock().unwrap().insert(77, Activity::Held {
               holder: holder.clone(),
               restore,
            });
            let attempts = ATTEMPTS.lock().unwrap().len();
            assert!(set_switch_unless_suppressed(77, GAME_ACTIVITY, true).is_err());
            assert_eq!(ATTEMPTS.lock().unwrap().len(), attempts);
            *FAIL_NEXT.lock().unwrap() = Some((77, false));
            assert!(suppress_for(77, !restore).is_err());
            assert!(matches!(ACTIVITY.lock().unwrap().get(&77),
               Some(Activity::Held { holder, restore: saved })
                  if holder.upgrade().is_none() && *saved == restore));
            replacement = Some(suppress_for(77, !restore).unwrap());
            Suppression { client: 77 }
         });
         let start = WRITES.lock().unwrap().len();
         drop(old);
         assert_eq!(WRITES.lock().unwrap().len(), start);
         assert!(set_switch_unless_suppressed(77, GAME_ACTIVITY, true).is_err());
         drop(replacement.take());
         assert_eq!(&WRITES.lock().unwrap()[start..], [(77, restore)]);
      }

      set_switch_unless_suppressed(77, GAME_ACTIVITY, false).unwrap();
   }

   fn retains_protection_after_failures() {
      assert!(!ACTIVITY.lock().unwrap().contains_key(&88));
      assert!(!ACTIVITY.lock().unwrap().contains_key(&99));
      let fail = |client, on| {
         *FAIL_NEXT.lock().unwrap() = Some((client, on));
         (ATTEMPTS.lock().unwrap().len(), WRITES.lock().unwrap().len())
      };
      let failed = |(attempts, writes)| {
         assert_eq!(ATTEMPTS.lock().unwrap().len(), attempts + 1);
         assert_eq!(WRITES.lock().unwrap().len(), writes);
         assert!(FAIL_NEXT.lock().unwrap().is_none());
      };
      let before = fail(88, false);
      assert!(set_switch_unless_suppressed(88, GAME_ACTIVITY, false).is_err());
      failed(before);
      assert!(!ACTIVITY.lock().unwrap().contains_key(&88));
      drop(suppress_for(88, true).unwrap());
      assert_eq!(WRITES.lock().unwrap().last(), Some(&(88, true)));

      set_switch_unless_suppressed(88, GAME_ACTIVITY, false).unwrap();
      let before = fail(88, true);
      assert!(set_switch_unless_suppressed(88, GAME_ACTIVITY, true).is_err());
      failed(before);
      drop(suppress_for(88, true).unwrap());
      assert_eq!(WRITES.lock().unwrap().last(), Some(&(88, false)));

      let held = suppress_for(99, true).unwrap();
      let before = fail(99, false);
      assert!(set_switch_unless_suppressed(99, GAME_ACTIVITY, false).is_err());
      failed(before);
      drop(held);
      assert_eq!(WRITES.lock().unwrap().last(), Some(&(99, true)));
      drop(suppress_for(99, true).unwrap());
      assert_eq!(WRITES.lock().unwrap().last(), Some(&(99, true)));

      for protected in [false, true] {
         if protected {
            set_switch_unless_suppressed(99, GAME_ACTIVITY, false).unwrap();
         }
         let before = fail(99, false);
         assert!(suppress_for(99, true).is_err());
         failed(before);
         assert_eq!(ACTIVITY.lock().unwrap().contains_key(&99), protected);
         drop(suppress_for(99, true).unwrap());
         assert_eq!(WRITES.lock().unwrap().last(), Some(&(99, !protected)));
      }

      for restore in [false, true] {
         set_switch_unless_suppressed(99, GAME_ACTIVITY, true).unwrap();
         let held = suppress_for(99, restore).unwrap();
         let before = fail(99, restore);
         drop(held);
         failed(before);
         assert!(matches!(
            ACTIVITY.lock().unwrap().get(&99),
            Some(Activity::Disabled)
         ));
         drop(suppress_for(99, true).unwrap());
         assert_eq!(WRITES.lock().unwrap().last(), Some(&(99, false)));
      }
   }
}
