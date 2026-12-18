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

use phoenix_runtime::discord::DiscordError;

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
   let mut held = SUPPRESSED.lock().unwrap_or_else(PoisonError::into_inner);
   if let Some((_, restore)) = held.get_mut(&client) {
      if on {
         return Err(DiscordError::SettingRefused {
            setting: key.to_owned(),
         });
      }
      set_switch_for(client, key, false)?;
      // An explicit successful disable must survive the final release.
      *restore = false;
      return Ok(());
   }
   // Do not allow a new suppression between the check and the write.
   let result = set_switch_for(client, key, on);
   drop(held);
   result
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
      let mut held = SUPPRESSED.lock().unwrap_or_else(PoisonError::into_inner);
      if !held
         .get(&self.client)
         .is_some_and(|(value, _)| std::ptr::eq(value.as_ptr(), self))
      {
         return;
      }
      let Some((_, restore)) = held.remove(&self.client) else {
         return;
      };
      if let Err(err) = set_switch_for(self.client, GAME_ACTIVITY, restore) {
         log::error!("restore game activity: {err}");
      }
      // A new holder must not hide activity before the previous restore
      // finishes.
      drop(held);
   }
}

type Suppressions = HashMap<usize, (Weak<Suppression>, bool)>;
static SUPPRESSED: LazyLock<Mutex<Suppressions>> = LazyLock::new(|| Mutex::new(HashMap::new()));

pub fn suppress(restore: bool) -> Result<Box<dyn Send + Sync>, DiscordError> {
   let user = phoenix_runtime::account::current_user().ok_or(DiscordError::NoSession)?;
   let client = crate::clients::for_user(user).ok_or(DiscordError::NoSession)?;
   suppress_for(client, restore)
}

fn suppress_for(client: usize, restore: bool) -> Result<Box<dyn Send + Sync>, DiscordError> {
   let mut held = SUPPRESSED.lock().unwrap_or_else(PoisonError::into_inner);
   if let Some(value) = held.get(&client).and_then(|(value, _)| value.upgrade()) {
      return Ok(Box::new(value));
   }
   let restore = held.get(&client).map_or(restore, |(_, restore)| *restore);
   set_switch_for(client, GAME_ACTIVITY, false)?;
   let value = Arc::new(Suppression { client });
   held.insert(client, (Arc::downgrade(&value), restore));
   drop(held);
   Ok(Box::new(value))
}

#[cfg(test)]
mod tests {
   use super::*;

   static WRITES: Mutex<Vec<(usize, bool)>> = Mutex::new(Vec::new());

   unsafe extern "C" fn record(
      out: *mut u8,
      client: *const c_void,
      _key: *const u8,
      _len: usize,
      value: *const BoolValue,
   ) -> *mut u8 {
      // SAFETY: set_switch_for supplies live, aligned arguments for this ABI.
      unsafe {
         WRITES
            .lock()
            .unwrap()
            .push((*client.cast::<usize>(), (*value).value != 0));
         out.cast::<u32>().write_unaligned(u32::MAX);
      }
      out
   }

   #[test]
   fn restores_only_the_last_holder_and_original_account() {
      SETTER.set(record as *const () as usize).unwrap();
      WRITES.lock().unwrap().clear();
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
      assert!(SUPPRESSED.lock().unwrap().is_empty());
   }
}
