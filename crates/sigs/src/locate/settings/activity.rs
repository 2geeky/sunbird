//! Atomic native settings update. Unknown callback layouts are refused.

use phoenix_hook::arm64::Insn;

use crate::{
   Found,
   index::{
      Func,
      Index,
      Isa,
      Native,
      Op,
   },
};
#[derive(Clone, Copy, Debug, serde::Serialize, serde::Deserialize)]
pub struct Update {
   pub apply:       usize,
   pub adapter:     usize,
   pub hide_vtable: usize,
   pub settings:    usize,
   pub status:      usize,
   pub shown:       usize,
}
fn table(ix: &Index<'_>, at: usize, size: usize) -> bool {
   ix.image.read_usize(at) == Some(0)
      && ix.image.read_usize(at + 8) == Some(size)
      && ix.image.read_usize(at + 16) == Some(8)
      && ix
         .image
         .read_usize(at + 24)
         .is_some_and(|call| ix.function(call).is_some_and(|f| f.start == call))
}
fn fields(f: Func<'_>) -> Found<(usize, usize)> {
   let steps = f.steps();
   let mut aliases = [None; 32];
   aliases[1] = Some(0isize);
   let mut tag = None;
   let mut shown = None;
   for (i, s) in steps.iter().enumerate() {
      match s.op {
         Op::Move { dst, src } => aliases[dst as usize] = aliases[src as usize],
         Op::Offset { reg, base, offset } => {
            aliases[reg as usize] = aliases[base as usize].map(|v| v + offset);
         },
         Op::Load {
            reg,
            base,
            offset,
            size: 8,
         } if aliases[base as usize].is_some()
            && steps
               .get(i + 1)
               .is_some_and(|s| matches!(s.op,Op::Cmp{reg:r,value:2}if r==reg)) =>
         {
            tag = Some(aliases[base as usize].unwrap() + offset);
         },
         Op::Store {
            base,
            offset,
            size: 1,
            ..
         } if aliases[base as usize].is_some() => {
            shown = Some(aliases[base as usize].unwrap() + offset);
         },
         _ => {},
      }
      if let Some((base, by)) = s.writeback {
         aliases[base as usize] = aliases[base as usize].map(|v| v + by);
      }
   }
   let (Some(tag), Some(shown)) = (tag, shown) else {
      return Err("missing native status fields".into());
   };
   if !(0..shown).contains(&tag) || shown > 4096 {
      return Err("invalid native status fields".into());
   }
   Ok((tag.cast_unsigned(), shown.cast_unsigned()))
}
fn zero_index(steps: &[&crate::index::Step]) -> bool {
   steps.windows(4).any(|w| {
      let (
         Op::Store {
            value: crate::index::Value::Reg(31),
            base: 31,
            offset: slot,
            size: 4,
         },
         Op::Offset {
            reg: index,
            base: 31,
            offset: point,
         },
         Op::Offset {
            reg: value,
            base: 31,
            ..
         },
         Op::StorePair {
            values, size: 8, ..
         },
      ) = (w[0].op, w[1].op, w[2].op, w[3].op)
      else {
         return false;
      };
      slot == point && values == [index, value]
   })
}

pub fn locate(ix: &Index<'_>) -> Found<Update> {
   if ix.isa != Isa::Aarch64 {
      return Err("native update ABI not calibrated for this ISA".into());
   }
   let setter = ix.func(super::user_settings_set(ix)?)?;
   let steps = setter.steps();
   let tail = u64::from_le_bytes(*b"ent_game");
   let hits = steps
      .iter()
      .enumerate()
      .filter(|(_, s)| matches!(s.op,Op::Imm{value,..}if value==tail))
      .map(|(i, _)| i)
      .collect::<Vec<_>>();
   if hits.len() != 1 {
      return Err(format!("game activity key branches: {}", hits.len()));
   }
   let start = hits[0];
   let prefix = &steps[start.saturating_sub(24)..start];
   for chunk in [*b"status.s", *b"how_curr"] {
      if !prefix
         .iter()
         .any(|s| matches!(s.op,Op::Imm{value,..}if value==u64::from_le_bytes(chunk)))
      {
         return Err("native activity key prefix".into());
      }
   }
   let body = steps[start..]
      .iter()
      .take_while(|s| !matches!(s.op, Op::Call(_)))
      .collect::<Vec<_>>();
   if body.len() > 48
      || !body
         .iter()
         .any(|s| matches!(s.native, Native::Arm64(Insn::Other(0xB241_07E9))))
   {
      return Err("native Boolean branch".into());
   }
   if !zero_index(&body) {
      return Err("native settings index is not zero".into());
   }
   let tables = body
      .iter()
      .filter_map(|s| {
         if let Op::Addr { target, .. } = s.op {
            Some(target)
         } else {
            None
         }
      })
      .collect::<Vec<_>>();
   let inner = tables
      .iter()
      .copied()
      .filter(|&at| table(ix, at, 8))
      .collect::<Vec<_>>();
   let outer = tables
      .iter()
      .copied()
      .filter(|&at| table(ix, at, 24))
      .collect::<Vec<_>>();
   if inner.len() != 1 || outer.len() != 1 {
      return Err(format!("native callback tables: {inner:x?} {outer:x?}"));
   }
   let apply = steps[start..]
      .iter()
      .find_map(|s| {
         if let Op::Call(to) = s.op {
            Some(to)
         } else {
            None
         }
      })
      .ok_or("native apply missing")?;
   let adapter = ix
      .image
      .read_usize(outer[0] + 32)
      .ok_or("native adapter missing")?;
   let adapter_func = ix.func(adapter)?;
   if adapter_func.start != adapter {
      return Err("native adapter entry".into());
   }
   dispatcher(ix, apply)?;
   let settings = snapshot(ix, adapter_func)?;
   let hide = ix.func(
      ix.image
         .read_usize(inner[0] + 24)
         .ok_or("native hide missing")?,
   )?;
   let (status, shown) = fields(hide)?;
   visibility(ix, hide, status, shown)?;
   if !(4096..=65536).contains(&settings) {
      return Err("native snapshot range".into());
   }
   Ok(Update {
      apply,
      adapter,
      hide_vtable: inner[0],
      settings,
      status,
      shown,
   })
}

fn dispatcher(ix: &Index<'_>, apply: usize) -> Found<()> {
   let apply_func = ix.func(apply)?;
   let apply_steps = apply_func.steps();
   if !apply_steps
      .iter()
      .any(|s| matches!(s.op, Op::Move { dst: 3, src: 2 }))
      || !apply_steps
         .iter()
         .any(|s| matches!(s.op, Op::Move { dst: 2, src: 1 }))
   {
      return Err("native dispatcher arguments".into());
   }
   let guard = apply_steps
      .iter()
      .find_map(|s| {
         if let Op::Call(to) = s.op {
            Some(to)
         } else {
            None
         }
      })
      .ok_or("native update guard")?;
   let guard_steps = ix.func(guard)?.steps();
   let calls = guard_steps
      .windows(5)
      .filter(|w| {
         matches!(w[0].op, Op::Load {
            reg:    9,
            base:   22,
            offset: 32,
            size:   8,
         }) && matches!(w[1].op, Op::Offset {
            reg: 8,
            base: 31,
            ..
         }) && matches!(w[2].op, Op::Offset {
            reg:    1,
            base:   23,
            offset: 16,
         }) && matches!(w[3].op, Op::Move { dst: 0, src: 21 })
            && matches!(w[4].native, Native::Arm64(Insn::Blr { rn: 9 }))
      })
      .count();
   if calls != 1
      || !guard_steps
         .iter()
         .any(|s| matches!(s.op, Op::Move { dst: 22, src: 3 }))
      || !guard_steps
         .iter()
         .any(|s| matches!(s.op, Op::Move { dst: 21, src: 2 }))
   {
      return Err("native exclusive callback ABI".into());
   }
   Ok(())
}

fn snapshot(ix: &Index<'_>, adapter_func: Func<'_>) -> Found<usize> {
   let clone = adapter_func
      .steps()
      .iter()
      .find_map(|s| {
         if let Op::Call(to) = s.op {
            Some(to)
         } else {
            None
         }
      })
      .ok_or("native snapshot missing")?;
   let reader = ix.func(clone)?.steps();
   let [a, b, c, d] = reader.as_slice() else {
      return Err("native snapshot reader shape".into());
   };
   let (reg, settings) = if let Op::Imm { reg, value } = a.op {
      (
         reg,
         usize::try_from(value).map_err(|_| "native snapshot field overflow")?,
      )
   } else {
      return Err("native snapshot field".into());
   };
   let Native::Arm64(Insn::Other(word)) = b.native else {
      return Err("native snapshot address".into());
   };
   if word & 0xFFE0_FC00 != 0x8B00_0000
      || word & 31 != 1
      || (word >> 5) & 31 != 0
      || (word >> 16) & 31 != u32::from(reg)
      || !matches!(c.op, Op::Move { dst: 0, src: 8 })
      || !matches!(d.op, Op::Jump(_))
   {
      return Err("native snapshot ABI".into());
   }
   Ok(settings)
}

fn visibility(ix: &Index<'_>, hide: Func<'_>, status: usize, shown: usize) -> Found<()> {
   let hide_steps = hide.steps();
   if !matches!(
      hide_steps.first().map(|s| s.op),
      Some(Op::Load {
         reg:    8,
         base:   0,
         offset: 0,
         size:   8,
      })
   ) || !matches!(
      hide_steps.get(1).map(|s| s.op),
      Some(Op::Store {
         base: 0,
         offset: 0,
         size: 8,
         ..
      })
   ) || !hide_steps.iter().any(|s| {
      matches!(s.op, Op::Load {
         reg:    19,
         base:   8,
         offset: 0,
         size:   1,
      })
   }) || !hide_steps.iter().any(|s| {
      matches!(s.op, Op::Store {
         value: crate::index::Value::Reg(19),
         base: 1,
         size: 1,
         ..
      })
   }) {
      return Err("native visibility callback ABI".into());
   }
   let init = hide_steps
      .iter()
      .filter_map(|s| {
         if let Op::Call(to) = s.op {
            Some(to)
         } else {
            None
         }
      })
      .collect::<Vec<_>>();
   if init.len() != 1 {
      return Err("native status initializer".into());
   }
   let init_steps = ix.func(init[0])?.steps();
   if !init_steps.windows(2).any(|w|matches!(w[0].op,Op::Imm{reg:9,value:2})
 && matches!(w[1].op,Op::Store{value:crate::index::Value::Reg(9),base:8,offset,size:1}if offset==(shown-status).cast_signed())) {
  return Err("native visibility default".into())
 }
   Ok(())
}

#[cfg(test)]
mod tests {
   use super::*;
   use crate::index::test_image::arm64;
   #[test]
   fn visibility_fields_follow_the_native_state_argument() {
      let words = [0xAA0103F4, 0xF84D0E88, 0xF100091F, 0x39058033, 0xD65F03C0];
      arm64(&words, |ix| {
         assert_eq!(
            fields(ix.func(crate::index::test_image::BASE).unwrap()).unwrap(),
            (0xD0, 0x160)
         )
      });
      arm64(
         &[0xAA0003F4, 0xF84D0E88, 0xF100091F, 0x39058033, 0xD65F03C0],
         |ix| assert!(fields(ix.func(crate::index::test_image::BASE).unwrap()).is_err()),
      );
   }
   #[test]
   fn settings_index_must_be_zero_and_passed_to_the_adapter() {
      for (store, accepted) in [(0xB90053FF, true), (0xB90053E0, false)] {
         arm64(
            &[store, 0x910143E8, 0x910083E9, 0xA93427A8, 0xD65F03C0],
            |ix| {
               let steps = ix.func(crate::index::test_image::BASE).unwrap().steps();
               assert_eq!(zero_index(&steps.iter().collect::<Vec<_>>()), accepted);
            },
         );
      }
   }
}
