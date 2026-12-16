//! Runs a module and reads its frame at the places that
//! `Engine::precompile_module_with_call_sites` reported, from inside the
//! import the module calls. The module stores each value before the call
//! so that it is computed by then. A float lives in no register across a call,
//! so every value here is in a stack slot.

use crate::call_sites::*;
use crate::*;
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::vec::Vec;

const WAT: &str = r#"
(module
  (import "h" "check" (func $check (param i32)))
  (memory 1)
  (data (i32.const 8) "\00\00\00\00\00\00\59\40")
  (func (export "run") (param $n i32) (param $p f64) (result f64) (local $x f64)
    ;; The first value of the local.
    (local.set $x (local.get $p))
    (f64.store (i32.const 16) (local.get $x))
    (call $check (i32.const 0))
    ;; A second value of the same local.
    (local.set $x (f64.mul (local.get $x) (f64.const 3)))
    (f64.store (i32.const 16) (local.get $x))
    (call $check (i32.const 1))
    ;; A value carried around a loop.
    (loop $again
      (local.set $x (f64.add (local.get $x) (f64.const 1.5)))
      (f64.store (i32.const 16) (local.get $x))
      (call $check (i32.const 2))
      (br_if $again (local.tee $n (i32.sub (local.get $n) (i32.const 1)))))
    ;; Assigned on one path only, as a rewind assigns a saved local.
    (if (i32.eqz (local.get $n))
      (then (local.set $x (f64.load (i32.const 8)))))
    (f64.store (i32.const 16) (local.get $x))
    (call $check (i32.const 3))
    (local.get $x)))
"#;

#[test]
fn the_frame_holds_each_value_where_reported() -> Result<()> {
    let mut config = Config::new();
    config.yurt_call_sites(true);
    let engine = Engine::new(&config)?;
    let local = vec![SavedValue::Local {
        index: 2,
        ty: SavedType::F64,
    }];
    let sites = (0..4).map(|ordinal| (ordinal, local.clone())).collect();
    let (bytes, answers) = engine
        .precompile_module_with_call_sites(&wat::parse_str(WAT)?, BTreeMap::from([(1, sites)]))?;
    let module = unsafe { Module::deserialize(&engine, &bytes)? };

    let seen = Arc::new(Mutex::new(Vec::new()));
    let mut store = Store::new(&engine, ());
    let check = Func::wrap(&mut store, {
        let seen = seen.clone();
        move |caller: Caller<'_, ()>, site: i32| {
            let values = answers[&1].sites[&(site as u32)].values.as_ref().unwrap();
            let Saved::Local {
                place: Ok(Place::Stack(offset)),
                ..
            } = values[0]
            else {
                panic!("site {site}: {values:?}");
            };
            // SAFETY: Wasm called this function through its trampoline,
            // so the store has that trampoline's frame pointer and with
            // it the frame pointer of `run`; nothing else writes them now.
            let context = caller.as_context().0.vm_store_context();
            let (fp, trampoline_fp) = unsafe {
                let trampoline_fp = *context.last_wasm_exit_trampoline_fp.get();
                (context.last_wasm_exit_fp(), trampoline_fp)
            };
            // The slot must be an aligned word of the frame of `run`:
            // below its frame pointer, and not below its stack pointer at
            // the call, which is past the trampoline's saved frame pointer
            // and return address. A wrong offset fails here and is not
            // read.
            let sp = trampoline_fp + 16;
            assert_eq!(fp % 16, 0, "site {site}: frame pointer {fp:#x}");
            assert!(offset < 0 && offset % 8 == 0, "site {site}: {offset}");
            let slot = fp.wrapping_add_signed(isize::try_from(offset).unwrap());
            assert!(sp <= slot && slot < fp, "site {site}: {offset}");
            // SAFETY: the frame of `run` is live while it calls, and the
            // address was just checked to be a word inside it.
            let bits = unsafe { *(slot as *const u64) };
            seen.lock().unwrap().push((site, f64::from_bits(bits)));
        }
    });
    let instance = Instance::new(&mut store, &module, &[check.into()])?;
    let run = instance.get_typed_func::<(i32, f64), f64>(&mut store, "run")?;
    assert_eq!(run.call(&mut store, (3, 2.0))?, 100.0);
    assert_eq!(
        *seen.lock().unwrap(),
        [
            (0, 2.0),
            (1, 6.0),
            (2, 7.5),
            (2, 9.0),
            (2, 10.5),
            (3, 100.0)
        ]
    );
    Ok(())
}
