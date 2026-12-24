#![cfg(not(miri))]

use crate::async_functions::{CountPending, PollOnce};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use wasmtime::format_err;
use wasmtime::*;
use wasmtime_test_macros::wasmtime_test;

fn build_engine(config: &mut Config) -> Result<Arc<Engine>> {
    config.epoch_interruption(true);
    Ok(Arc::new(Engine::new(&config)?))
}

fn make_env<T: 'static>(engine: &Engine) -> Linker<T> {
    let mut linker = Linker::new(engine);
    let engine = engine.clone();

    linker
        .func_new(
            "",
            "bump_epoch",
            FuncType::new(&engine, None, None),
            move |_caller, _params, _results| {
                engine.increment_epoch();
                Ok(())
            },
        )
        .unwrap();

    linker
}

enum InterruptMode {
    Trap,
    Callback(fn(StoreHookState<usize>) -> Result<UpdateDeadline>),
    Yield(u64),
}

/// Run a test with the given wasm, giving an initial deadline of
/// `initial` ticks in the future, and either configuring the wasm to
/// yield and set a deadline `delta` ticks in the future if `delta` is
/// `Some(..)` or trapping if `delta` is `None`.
///
/// Returns `Some((yields, store))` if function completed normally, giving
/// the number of yields that occurred, or `None` if a trap occurred.
async fn run_and_count_yields_or_trap<F: Fn(Arc<Engine>)>(
    config: &mut Config,
    wasm: &str,
    initial: u64,
    delta: InterruptMode,
    setup_func: F,
) -> Result<Option<(usize, usize)>> {
    let engine = build_engine(config)?;
    let linker = make_env::<usize>(&engine);
    let module = Module::new(&engine, wasm)?;
    let mut store = Store::new(&engine, 0);
    store.set_epoch_deadline(initial);
    match delta {
        InterruptMode::Yield(delta) => {
            store.epoch_deadline_async_yield_and_update(delta);
        }
        InterruptMode::Callback(func) => {
            store.epoch_deadline_callback(func);
        }
        InterruptMode::Trap => {
            store.epoch_deadline_trap();
        }
    }

    let engine_clone = engine.clone();
    setup_func(engine_clone);

    let instance = linker.instantiate_async(&mut store, &module).await?;
    let f = instance.get_func(&mut store, "run").unwrap();
    let (result, yields) =
        CountPending::new(Box::pin(f.call_async(&mut store, &[], &mut []))).await;
    let store = store.data();
    Ok(result.ok().map(|_| (yields, *store)))
}

#[wasmtime_test]
async fn epoch_yield_at_func_entry(config: &mut Config) -> Result<()> {
    // Should yield at start of call to func $subfunc.
    assert_eq!(
        Some((1, 0)),
        run_and_count_yields_or_trap(
            config,
            "
            (module
                (import \"\" \"bump_epoch\" (func $bump))
                (func (export \"run\")
                    call $bump  ;; bump epoch
                    call $subfunc) ;; call func; will notice new epoch and yield
                (func $subfunc))
            ",
            1,
            InterruptMode::Yield(1),
            |_| {},
        )
        .await?
    );
    Ok(())
}

#[wasmtime_test]
async fn epoch_yield_at_loop_header(config: &mut Config) -> Result<()> {
    // Should yield at top of loop, once per five iters.
    assert_eq!(
        Some((2, 0)),
        run_and_count_yields_or_trap(
            config,
            "
            (module
                (import \"\" \"bump_epoch\" (func $bump))
                (func (export \"run\")
                    (local $i i32)
                    (local.set $i (i32.const 10))
                    (loop $l
                        call $bump
                        (br_if $l (local.tee $i (i32.sub (local.get $i) (i32.const 1)))))))
            ",
            0,
            InterruptMode::Yield(5),
            |_| {},
        )
        .await?
    );
    Ok(())
}

#[wasmtime_test]
async fn epoch_yield_immediate(config: &mut Config) -> Result<()> {
    // We should see one yield immediately when the initial deadline
    // is zero.
    assert_eq!(
        Some((1, 0)),
        run_and_count_yields_or_trap(
            config,
            "
            (module
                (import \"\" \"bump_epoch\" (func $bump))
                (func (export \"run\")))
            ",
            0,
            InterruptMode::Yield(1),
            |_| {},
        )
        .await?
    );
    Ok(())
}

#[wasmtime_test]
async fn epoch_yield_only_once(config: &mut Config) -> Result<()> {
    // We should yield from the subfunction, and then when we return
    // to the outer function and hit another loop header, we should
    // not yield again (the double-check block will reload the correct
    // epoch).
    assert_eq!(
        Some((1, 0)),
        run_and_count_yields_or_trap(
            config,
            "
            (module
                (import \"\" \"bump_epoch\" (func $bump))
                (func (export \"run\")
                  (local $i i32)
                  (call $subfunc)
                  (local.set $i (i32.const 0))
                  (loop $l
                    (br_if $l (i32.eq (i32.const 10)
                                      (local.tee $i (i32.add (i32.const 1) (local.get $i)))))))
                (func $subfunc
                  (call $bump)))
            ",
            1,
            InterruptMode::Yield(1),
            |_| {},
        )
        .await?
    );
    Ok(())
}

#[wasmtime_test]
async fn epoch_interrupt_infinite_loop(config: &mut Config) -> Result<()> {
    assert_eq!(
        None,
        run_and_count_yields_or_trap(
            config,
            "
            (module
                (import \"\" \"bump_epoch\" (func $bump))
                (func (export \"run\")
                  (loop $l
                    (br $l))))
            ",
            1,
            InterruptMode::Trap,
            |engine| {
                std::thread::spawn(move || {
                    std::thread::sleep(std::time::Duration::from_millis(50));
                    engine.increment_epoch();
                });
            },
        )
        .await?
    );
    Ok(())
}

#[wasmtime_test]
async fn epoch_interrupt_function_entries(config: &mut Config) -> Result<()> {
    assert_eq!(
        None,
        run_and_count_yields_or_trap(
            config,
            "
            (module
                (import \"\" \"bump_epoch\" (func $bump))
                (func (export \"run\")
                  call $f1
                  call $f1
                  call $f1
                  call $f1
                  call $f1
                  call $f1
                  call $f1
                  call $f1
                  call $f1
                  call $f1)
                (func $f1
                  call $f2
                  call $f2
                  call $f2
                  call $f2
                  call $f2
                  call $f2
                  call $f2
                  call $f2
                  call $f2
                  call $f2)
                (func $f2
                  call $f3
                  call $f3
                  call $f3
                  call $f3
                  call $f3
                  call $f3
                  call $f3
                  call $f3
                  call $f3
                  call $f3)
                (func $f3
                  call $f4
                  call $f4
                  call $f4
                  call $f4
                  call $f4
                  call $f4
                  call $f4
                  call $f4
                  call $f4
                  call $f4)
                (func $f4
                  call $f5
                  call $f5
                  call $f5
                  call $f5
                  call $f5
                  call $f5
                  call $f5
                  call $f5
                  call $f5
                  call $f5)
                (func $f5
                  call $f6
                  call $f6
                  call $f6
                  call $f6
                  call $f6
                  call $f6
                  call $f6
                  call $f6
                  call $f6
                  call $f6)
                (func $f6
                  call $f7
                  call $f7
                  call $f7
                  call $f7
                  call $f7
                  call $f7
                  call $f7
                  call $f7
                  call $f7
                  call $f7)
                (func $f7
                  call $f8
                  call $f8
                  call $f8
                  call $f8
                  call $f8
                  call $f8
                  call $f8
                  call $f8
                  call $f8
                  call $f8)
                (func $f8
                  call $f9
                  call $f9
                  call $f9
                  call $f9
                  call $f9
                  call $f9
                  call $f9
                  call $f9
                  call $f9
                  call $f9)
                (func $f9))
            ",
            1,
            InterruptMode::Trap,
            |engine| {
                std::thread::spawn(move || {
                    std::thread::sleep(std::time::Duration::from_millis(50));
                    engine.increment_epoch();
                });
            },
        )
        .await?
    );
    Ok(())
}

#[wasmtime_test]
async fn epoch_callback_continue(config: &mut Config) -> Result<()> {
    assert_eq!(
        Some((0, 1)),
        run_and_count_yields_or_trap(
            config,
            "
            (module
                (import \"\" \"bump_epoch\" (func $bump))
                (func (export \"run\")
                    call $bump  ;; bump epoch
                    call $subfunc) ;; call func; will notice new epoch and yield
                (func $subfunc))
            ",
            1,
            InterruptMode::Callback(|mut cx| {
                let s = cx.data_mut();
                *s += 1;
                Ok(UpdateDeadline::Continue(1))
            }),
            |_| {},
        )
        .await?
    );
    Ok(())
}

#[wasmtime_test]
async fn epoch_callback_yield(config: &mut Config) -> Result<()> {
    assert_eq!(
        Some((1, 1)),
        run_and_count_yields_or_trap(
            config,
            "
            (module
                (import \"\" \"bump_epoch\" (func $bump))
                (func (export \"run\")
                    call $bump  ;; bump epoch
                    call $subfunc) ;; call func; will notice new epoch and yield
                (func $subfunc))
            ",
            1,
            InterruptMode::Callback(|mut cx| {
                let s = cx.data_mut();
                *s += 1;
                Ok(UpdateDeadline::Yield(1))
            }),
            |_| {},
        )
        .await?
    );

    Ok(())
}

#[wasmtime_test]
async fn epoch_callback_yield_custom(config: &mut Config) -> Result<()> {
    assert_eq!(
        Some((1, 1)),
        run_and_count_yields_or_trap(
            config,
            "
            (module
                (import \"\" \"bump_epoch\" (func $bump))
                (func (export \"run\")
                    call $bump  ;; bump epoch
                    call $subfunc) ;; call func; will notice new epoch and yield
                (func $subfunc))
            ",
            1,
            InterruptMode::Callback(|mut cx| {
                let s = cx.data_mut();
                *s += 1;
                let fut = Box::pin(tokio::task::yield_now());
                Ok(UpdateDeadline::YieldCustom(1, fut))
            }),
            |_| {},
        )
        .await?
    );
    Ok(())
}

#[wasmtime_test]
async fn epoch_callback_trap(config: &mut Config) -> Result<()> {
    assert_eq!(
        None,
        run_and_count_yields_or_trap(
            config,
            "
            (module
                (import \"\" \"bump_epoch\" (func $bump))
                (func (export \"run\")
                    call $bump  ;; bump epoch
                    call $subfunc) ;; call func; will notice new epoch and yield
                (func $subfunc))
            ",
            1,
            InterruptMode::Callback(|_| Err(format_err!("Failing in callback"))),
            |_| {},
        )
        .await?
    );
    Ok(())
}

#[wasmtime_test]
async fn drop_future_on_epoch_yield(config: &mut Config) -> Result<()> {
    let wasm = "
    (module
      (import \"\" \"bump_epoch\" (func $bump))
      (import \"\" \"im_alive\" (func $im_alive))
      (import \"\" \"oops\" (func $oops))
      (func (export \"run\")
        (call $im_alive)
        (call $bump)
        (call $subfunc)  ;; subfunc entry to do epoch check
        (call $oops))
      (func $subfunc))
    ";

    let engine = build_engine(config)?;
    let mut linker = make_env::<()>(&engine);

    // Create a few helpers for the Wasm to call.
    let alive_flag = Arc::new(AtomicBool::new(false));
    let alive_flag_clone = alive_flag.clone();
    linker
        .func_new(
            "",
            "oops",
            FuncType::new(&engine, None, None),
            move |_caller, _params, _results| {
                panic!("Should not have reached this point!");
            },
        )
        .unwrap();
    linker
        .func_new(
            "",
            "im_alive",
            FuncType::new(&engine, None, None),
            move |_caller, _params, _results| {
                alive_flag_clone.store(true, Ordering::Release);
                Ok(())
            },
        )
        .unwrap();

    let module = Module::new(&engine, wasm).unwrap();
    let mut store = Store::new(&engine, ());

    store.set_epoch_deadline(1);
    store.epoch_deadline_async_yield_and_update(1);

    let instance = linker.instantiate_async(&mut store, &module).await.unwrap();
    let f = instance.get_func(&mut store, "run").unwrap();
    let _ = PollOnce::new(Box::pin(f.call_async(&mut store, &[], &mut []))).await;

    assert_eq!(true, alive_flag.load(Ordering::Acquire));
    Ok(())
}

/// A deadline of `u64::MAX` must mean "effectively never", not "immediately".
///
/// Once the epoch has advanced, computing `current_epoch + delta` overflows for
/// a deadline of `u64::MAX`: debug builds panic and release builds wrap the
/// deadline into the past, which interrupts execution at the first check point.
#[wasmtime_test]
fn epoch_deadline_does_not_overflow(config: &mut Config) -> Result<()> {
    let engine = build_engine(config)?;
    // A loop gives the engine check points to interrupt at, so a deadline that
    // wrapped into the past would trap here rather than running to completion.
    let module = Module::new(
        &engine,
        r#"
            (module
                (func (export "run")
                    (local i32)
                    (loop $l
                        (local.set 0 (i32.add (local.get 0) (i32.const 1)))
                        (br_if $l (i32.lt_u (local.get 0) (i32.const 1000))))
                )
            )
        "#,
    )?;
    let mut store = Store::new(&engine, ());
    store.set_epoch_deadline(1);
    store.epoch_deadline_trap();
    let instance = Instance::new(&mut store, &module, &[])?;
    let run = instance.get_typed_func::<(), ()>(&mut store, "run")?;

    // Advance the epoch so that adding `u64::MAX` below would overflow.
    engine.increment_epoch();
    store.set_epoch_deadline(u64::MAX);

    run.call(&mut store, ())?;
    Ok(())
}

/// `u64::MAX` is not a free value for a deadline: `new_epoch` hands the deadline back to
/// wasm as a `u64` and reserves exactly that value for the unwinding sentinel. A deadline
/// that lands on it would be reported to wasm as an unwinding host call.
#[wasmtime_test]
fn epoch_deadline_never_equals_sentinel(config: &mut Config) -> Result<()> {
    let engine = build_engine(config)?;
    let module = Module::new(
        &engine,
        r#"
            (module
                (func (export "run")
                    (local i32)
                    (loop $l
                        (local.set 0 (i32.add (local.get 0) (i32.const 1)))
                        (br_if $l (i32.lt_u (local.get 0) (i32.const 1000))))
                )
            )
        "#,
    )?;
    let mut store = Store::new(&engine, ());
    engine.increment_epoch(); // current_epoch = 1
    store.set_epoch_deadline(1); // deadline = 2
    // Ask for the next deadline to land exactly on `u64::MAX`.
    store.epoch_deadline_callback(|_| Ok(UpdateDeadline::Continue(u64::MAX - 2)));
    engine.increment_epoch(); // current_epoch = 2, which reaches the deadline above

    let instance = Instance::new(&mut store, &module, &[])?;
    let run = instance.get_typed_func::<(), ()>(&mut store, "run")?;
    run.call(&mut store, ())?;
    Ok(())
}

/// Store data for the re-entry tests: what each callback saw.
#[derive(Default)]
struct Reentry {
    outer: usize,
    nested: usize,
    /// The exported function the outer callback calls.
    inner: Option<TypedFunc<(), ()>>,
    /// A module the outer callback instantiates instead, with a start.
    module: Option<Module>,
    /// The nested callback fails on its first deadline.
    nested_fails: bool,
    /// What `epoch_context_mut` returned in a call hook.
    hook_context: Option<bool>,
    /// The outer callback re-enters without installing a nested callback.
    no_nested: bool,
}

const REENTRY_WAT: &str = "
    (module
        (import \"\" \"bump_epoch\" (func $bump))
        (func (export \"run\")
            call $bump      ;; the next epoch check calls the outer callback
            call $subfunc
            call $bump      ;; the outer callback again, not the nested one
            call $subfunc)
        (func (export \"inner\")
            call $bump      ;; two deadlines inside the outer callback
            call $subfunc
            call $bump
            call $subfunc)
        (func $subfunc)
        (memory 1)
        (func (export \"grow\")
            (drop (memory.grow (i32.const 1))))
        (func (export \"run_grown\") (result i32)
            call $bump      ;; the outer callback calls `grow`
            call $subfunc
            ;; the second page exists only after the nested grow
            (i32.store (i32.const 65536) (i32.const 7))
            (i32.load (i32.const 65536))))
";

/// A `try_table` around an epoch check (needs the exceptions proposal, so
/// kept out of the module the other tests share).
const REENTRY_TRY_WAT: &str = "
    (module
        (import \"\" \"bump_epoch\" (func $bump))
        (func (export \"inner\"))
        (func (export \"run_try\")
            (block $caught
                (try_table (catch_all $caught)
                    call $bump  ;; the outer callback's nested call throws
                    call $subfunc)))
        (func $subfunc))
";

/// The outer callback: on its first deadline, install the nested callback
/// and re-enter wasm (a call, or an instantiation running a start).
fn reenter(mut state: StoreHookState<'_, Reentry>) -> Result<UpdateDeadline> {
    state.data_mut().outer += 1;
    if state.data().outer == 1 {
        let mut cx = state.epoch_context_mut().unwrap();
        let no_nested = cx.data().no_nested;
        if !no_nested {
            cx.epoch_deadline_callback(|mut nested| {
                nested.data_mut().nested += 1;
                if nested.data().nested_fails {
                    return Err(format_err!("nested callback failed"));
                }
                Ok(UpdateDeadline::Continue(1))
            });
        }
        cx.set_epoch_deadline(1);
        if let Some(module) = cx.data().module.clone() {
            let linker = make_env::<Reentry>(cx.engine());
            linker.instantiate(&mut cx, &module)?;
        } else {
            let inner = cx.data().inner.clone().unwrap();
            inner.call(&mut cx, ())?;
        }
    }
    Ok(UpdateDeadline::Continue(1))
}

fn reentry_store(config: &mut Config, inner: &str) -> Result<(Store<Reentry>, Instance)> {
    reentry_store_of(config, REENTRY_WAT, inner)
}

fn reentry_store_of(
    config: &mut Config,
    wat: &str,
    inner: &str,
) -> Result<(Store<Reentry>, Instance)> {
    let engine = build_engine(config)?;
    let linker = make_env::<Reentry>(&engine);
    let module = Module::new(&engine, wat)?;
    let mut store = Store::new(&engine, Reentry::default());
    store.set_epoch_deadline(1);
    store.epoch_deadline_callback(reenter);
    let instance = linker.instantiate(&mut store, &module)?;
    let inner = instance.get_typed_func::<(), ()>(&mut store, inner)?;
    store.data_mut().inner = Some(inner);
    Ok((store, instance))
}

fn run_of(store: &mut Store<Reentry>, instance: &Instance) -> Result<TypedFunc<(), ()>> {
    instance.get_typed_func::<(), ()>(store, "run")
}

/// An epoch callback re-enters wasm through its mutable context; a nested
/// callback it installs handles both deadlines the nested call reaches, and
/// the original callback is back once the outer one returns.
#[wasmtime_test]
fn epoch_callback_reenters_with_nested_callback(config: &mut Config) -> Result<()> {
    let (mut store, instance) = reentry_store(config, "inner")?;
    run_of(&mut store, &instance)?.call(&mut store, ())?;
    assert_eq!(store.data().outer, 2);
    assert_eq!(store.data().nested, 2);
    Ok(())
}

/// The same when the outer callback instantiates a module whose start
/// function reaches a deadline.
#[wasmtime_test]
fn epoch_callback_instantiates_with_nested_callback(config: &mut Config) -> Result<()> {
    let (mut store, instance) = reentry_store(config, "inner")?;
    let started = Module::new(
        store.engine(),
        "
        (module
            (import \"\" \"bump_epoch\" (func $bump))
            (func $start call $bump call $subfunc)
            (func $subfunc)
            (start $start))
        ",
    )?;
    store.data_mut().module = Some(started);
    run_of(&mut store, &instance)?.call(&mut store, ())?;
    assert_eq!(store.data().outer, 2);
    assert_eq!(store.data().nested, 1);
    Ok(())
}

/// A nested callback's error traps the outer callback's call; the store
/// keeps the original callback for its next entry.
#[wasmtime_test]
fn epoch_callback_restored_after_nested_error(config: &mut Config) -> Result<()> {
    let (mut store, instance) = reentry_store(config, "inner")?;
    let run = run_of(&mut store, &instance)?;
    store.data_mut().nested_fails = true;
    let error = run.call(&mut store, ()).unwrap_err();
    assert!(
        format!("{error:?}").contains("nested callback failed"),
        "{error:?}"
    );
    assert_eq!((store.data().outer, store.data().nested), (1, 1));
    // The outer callback, not the failing nested one, takes the next
    // deadlines; it no longer re-enters (`outer` is past 1).
    store.set_epoch_deadline(1);
    run.call(&mut store, ())?;
    assert_eq!((store.data().outer, store.data().nested), (3, 1));
    Ok(())
}

/// Without a nested callback, the nested call traps at its first deadline:
/// the store's own callback is out while the outer one runs.
#[wasmtime_test]
fn epoch_callback_reentry_without_nested_callback_traps(config: &mut Config) -> Result<()> {
    let (mut store, instance) = reentry_store(config, "inner")?;
    store.data_mut().no_nested = true;
    let error = run_of(&mut store, &instance)?
        .call(&mut store, ())
        .unwrap_err();
    assert_eq!(
        error.downcast_ref::<Trap>(),
        Some(&Trap::Interrupt),
        "{error:?}"
    );
    Ok(())
}

/// The interrupted function sees what the nested call changed: a memory
/// grown by the nested call.
#[wasmtime_test]
fn epoch_callback_nested_grow_is_seen(config: &mut Config) -> Result<()> {
    let (mut store, instance) = reentry_store(config, "grow")?;
    let run = instance.get_typed_func::<(), i32>(&mut store, "run_grown")?;
    assert_eq!(run.call(&mut store, ())?, 7);
    Ok(())
}

/// An exception that escapes the callback is not thrown into the
/// interrupted code: a `catch_all` around it does not catch it, and the call
/// traps.
#[wasmtime_test(wasm_features(exceptions))]
fn epoch_callback_exception_does_not_reach_interrupted_code(config: &mut Config) -> Result<()> {
    let (mut store, instance) = reentry_store_of(config, REENTRY_TRY_WAT, "inner")?;
    let throwing = Module::new(
        store.engine(),
        "
        (module
            (tag $t)
            (func $start (throw $t))
            (start $start))
        ",
    )?;
    store.data_mut().module = Some(throwing);
    let run = instance.get_typed_func::<(), ()>(&mut store, "run_try")?;
    let error = run.call(&mut store, ()).unwrap_err();
    assert!(
        format!("{error:?}").contains("let a wasm exception escape"),
        "{error:?}"
    );
    assert!(!store.has_pending_exception());
    Ok(())
}

/// A call hook gets no mutable context.
#[wasmtime_test]
fn call_hook_has_no_epoch_context(config: &mut Config) -> Result<()> {
    let (mut store, instance) = reentry_store(config, "inner")?;
    store.call_hook(|mut state, _| {
        let has = state.epoch_context_mut().is_some();
        state.data_mut().hook_context = Some(has);
        Ok(())
    });
    run_of(&mut store, &instance)?.call(&mut store, ())?;
    assert_eq!(store.data().hook_context, Some(false));
    Ok(())
}

/// With fuel on, an epoch callback gets no mutable context either.
#[wasmtime_test]
fn epoch_context_refused_with_fuel(config: &mut Config) -> Result<()> {
    config.consume_fuel(true);
    let engine = build_engine(config)?;
    let module = Module::new(&engine, "(module (func (export \"run\") (loop br 0)))")?;
    let mut store = Store::new(&engine, None::<bool>);
    store.set_fuel(u64::MAX)?;
    store.set_epoch_deadline(1);
    store.epoch_deadline_callback(|mut state| {
        let has = state.epoch_context_mut().is_some();
        *state.data_mut() = Some(has);
        Ok(UpdateDeadline::Interrupt)
    });
    let run =
        Instance::new(&mut store, &module, &[])?.get_typed_func::<(), ()>(&mut store, "run")?;
    engine.increment_epoch();
    assert!(run.call(&mut store, ()).is_err());
    assert_eq!(*store.data(), Some(false));
    Ok(())
}

/// A loop with more live values of each kind than there are registers, that
/// makes no call. A call of the same function writes to every register that the
/// loop uses.
fn live_values_wat(vectors: bool) -> String {
    let mut types = vec![("i32", 20), ("i64", 20), ("f32", 20), ("f64", 20)];
    if vectors {
        types.push(("v128", 40));
    }
    let [mut locals, mut start, mut step, mut end] = [const { String::new() }; 4];
    for (ty, count) in types {
        let shape = if ty == "v128" { "i64x2" } else { ty };
        for i in 0..count {
            let next = (i + 1) % count;
            locals += &format!("(local ${ty}{i} {ty})");
            start += &match ty {
                "v128" => format!(
                    "(local.set ${ty}{i} (i64x2.replace_lane 1
                        (i64x2.splat (i64.add (local.get $seed) (i64.const {i})))
                        (i64.const {next})))"
                ),
                "i64" => format!("(local.set $i64{i} (i64.add (local.get $seed) (i64.const {i})))"),
                "i32" => format!(
                    "(local.set $i32{i} (i32.add (i32.wrap_i64 (local.get $seed)) (i32.const {i})))"
                ),
                _ => format!(
                    "(local.set ${ty}{i} ({ty}.convert_i64_s (i64.add (local.get $seed) (i64.const {i}))))"
                ),
            };
            step += &format!(
                "(local.set ${ty}{i} ({shape}.add (local.get ${ty}{i}) (local.get ${ty}{next})))"
            );
            end += "(call $mix ";
            end += &match ty {
                "v128" => format!(
                    "(i64.xor (i64x2.extract_lane 0 (local.get $v128{i}))
                              (i64x2.extract_lane 1 (local.get $v128{i})))"
                ),
                "i64" => format!("(local.get $i64{i})"),
                "i32" => format!("(i64.extend_i32_u (local.get $i32{i}))"),
                "f32" => format!("(i64.extend_i32_u (i32.reinterpret_f32 (local.get $f32{i})))"),
                _ => format!("(i64.reinterpret_f64 (local.get $f64{i}))"),
            };
            end += ")";
        }
    }
    format!(
        "(module
            (global $hash (mut i64) (i64.const 0))
            (func $mix (param i64)
                (global.set $hash
                    (i64.add (i64.mul (global.get $hash) (i64.const 31)) (local.get 0))))
            (func (export \"run\") (param $seed i64) (param $n i32) (result i64)
                {locals}
                (global.set $hash (i64.const 0))
                {start}
                (loop $l
                    {step}
                    (br_if $l (local.tee $n (i32.sub (local.get $n) (i32.const 1)))))
                {end}
                (global.get $hash)))"
    )
}

/// Every value that is live at an epoch check is the same after a callback
/// that runs guest code, whatever registers that code writes to.
fn live_values_survive(config: &mut Config, vectors: bool) -> Result<()> {
    const N: i32 = 5;
    let engine = build_engine(config)?;
    let module = Module::new(&engine, live_values_wat(vectors))?;
    let mut store = Store::new(&engine, None::<TypedFunc<(i64, i32), i64>>);
    let run = |store: &mut Store<_>| -> Result<_> {
        let instance = Instance::new(&mut *store, &module, &[])?;
        instance.get_typed_func::<(i64, i32), i64>(store, "run")
    };
    let interrupted = run(&mut store)?;
    let other = run(&mut store)?;

    store.set_epoch_deadline(1);
    let expected = interrupted.call(&mut store, (1000, N))?;

    *store.data_mut() = Some(other);
    let callbacks = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let counter = callbacks.clone();
    store.epoch_deadline_callback(move |mut state| {
        counter.fetch_add(1, Ordering::Relaxed);
        let mut cx = state.epoch_context_mut().unwrap();
        cx.set_epoch_deadline(1);
        let other = cx.data().clone().unwrap();
        other.call(&mut cx, (-77, 3))?;
        // The deadline is reached again at once, so every check calls this.
        Ok(UpdateDeadline::Continue(0))
    });
    store.set_epoch_deadline(0);
    assert_eq!(interrupted.call(&mut store, (1000, N))?, expected);
    // The function's entry, each turn of its loop, and the calls of `$mix`.
    let mixed = if vectors { 120 } else { 80 };
    assert_eq!(callbacks.load(Ordering::Relaxed), 1 + N as usize + mixed);
    Ok(())
}

#[wasmtime_test]
fn epoch_callback_keeps_live_values(config: &mut Config) -> Result<()> {
    live_values_survive(config, false)
}

#[wasmtime_test(strategies(not(Winch)), wasm_features(simd))]
fn epoch_callback_keeps_live_vectors(config: &mut Config) -> Result<()> {
    live_values_survive(config, true)
}

/// A reference that is live at an epoch check still names its object after a
/// callback that collects garbage, also when the collector moves the object.
/// The callback then allocates more than the heap holds, to write over what the
/// collection freed.
#[wasmtime_test(collectors(All), wasm_features(gc, function_references))]
fn epoch_callback_collects_with_live_references(config: &mut Config) -> Result<()> {
    let engine = build_engine(config)?;
    let module = Module::new(
        &engine,
        "(module
            (type $s (struct (field (mut i32))))
            (func (export \"run\") (param $n i32) (result i32)
                (local $a (ref null $s)) (local $b (ref null $s))
                (local.set $a (struct.new $s (i32.const 40)))
                (local.set $b (struct.new $s (i32.const 2)))
                (loop $l
                    (br_if $l (local.tee $n (i32.sub (local.get $n) (i32.const 1)))))
                (i32.add (struct.get $s 0 (local.get $a))
                         (struct.get $s 0 (local.get $b))))
            (func (export \"litter\")
                (local $n i32)
                (local.set $n (i32.const 3000))
                (loop $l
                    (drop (struct.new $s (i32.const -1)))
                    (br_if $l (local.tee $n (i32.sub (local.get $n) (i32.const 1)))))))",
    )?;
    let mut store = Store::new(&engine, (0, None::<TypedFunc<(), ()>>));
    let instance = Instance::new(&mut store, &module, &[])?;
    let run = instance.get_typed_func::<i32, i32>(&mut store, "run")?;
    let litter = instance.get_typed_func::<(), ()>(&mut store, "litter")?;
    store.data_mut().1 = Some(litter);
    store.epoch_deadline_callback(|mut state| {
        state.data_mut().0 += 1;
        let mut cx = state.epoch_context_mut().unwrap();
        cx.gc(None)?;
        cx.set_epoch_deadline(1);
        let litter = cx.data().1.clone().unwrap();
        litter.call(&mut cx, ())?;
        Ok(UpdateDeadline::Continue(0))
    });
    store.set_epoch_deadline(0);
    assert_eq!(run.call(&mut store, 3)?, 42);
    assert_eq!(store.data().0, 4);
    Ok(())
}

/// A guest that is interrupted at every depth of its stack, down to the limit,
/// gets the trap of a stack overflow.
#[wasmtime_test]
fn epoch_callback_at_the_stack_limit(config: &mut Config) -> Result<()> {
    let engine = build_engine(config)?;
    let module = Module::new(
        &engine,
        "(module (func $f (export \"run\") (call $f) (call $f)))",
    )?;
    let mut store = Store::new(&engine, 0);
    store.set_epoch_deadline(0);
    store.epoch_deadline_callback(|mut state| {
        *state.data_mut() += 1;
        Ok(UpdateDeadline::Continue(0))
    });
    let instance = Instance::new(&mut store, &module, &[])?;
    let run = instance.get_typed_func::<(), ()>(&mut store, "run")?;
    let error = run.call(&mut store, ()).unwrap_err();
    assert_eq!(error.downcast::<Trap>()?, Trap::StackOverflow);
    assert!(*store.data() > 100, "{} callbacks", store.data());
    Ok(())
}

/// The callback makes a `Rooted` reference, keeps a copy in the store data,
/// and returns `result`; the interrupted call fails either way.
fn rooted_in_callback(
    config: &mut Config,
    result: fn() -> Result<UpdateDeadline>,
) -> Result<(Store<Option<Rooted<ExternRef>>>, Result<()>)> {
    let engine = build_engine(config)?;
    let module = Module::new(&engine, "(module (func (export \"run\") (loop br 0)))")?;
    let mut store = Store::new(&engine, None::<Rooted<ExternRef>>);
    store.set_epoch_deadline(1);
    store.epoch_deadline_callback(move |mut state| {
        let mut cx = state.epoch_context_mut().unwrap();
        let made = ExternRef::new(&mut cx, 42u32)?;
        assert!(made.data(&cx).is_ok());
        *cx.data_mut() = Some(made);
        result()
    });
    let run =
        Instance::new(&mut store, &module, &[])?.get_typed_func::<(), ()>(&mut store, "run")?;
    engine.increment_epoch();
    let outcome = run.call(&mut store, ());
    Ok((store, outcome))
}

/// A `Rooted` reference the callback creates is unrooted when the callback
/// returns, as it is for a host function, under every collector.
#[wasmtime_test(collectors(All), wasm_features(reference_types))]
fn epoch_callback_roots_are_released(config: &mut Config) -> Result<()> {
    let (store, outcome) = rooted_in_callback(config, || Ok(UpdateDeadline::Interrupt))?;
    assert!(outcome.is_err());
    let made = store.data().expect("the callback ran");
    assert!(
        made.data(&store).is_err(),
        "the callback's root outlived it"
    );
    Ok(())
}

/// The same when the callback returns an error.
#[wasmtime_test(collectors(All), wasm_features(reference_types))]
fn epoch_callback_roots_are_released_on_error(config: &mut Config) -> Result<()> {
    let (store, outcome) = rooted_in_callback(config, || Err(format_err!("the callback failed")))?;
    let error = outcome.unwrap_err();
    assert!(
        format!("{error:?}").contains("the callback failed"),
        "{error:?}"
    );
    let made = store.data().expect("the callback ran");
    assert!(
        made.data(&store).is_err(),
        "the callback's root outlived it"
    );
    Ok(())
}

/// After a panic in the callback the store has the callback again, and it
/// handles the next deadline. The `Rooted` reference it made stays rooted, as
/// after a panic in a host function.
#[wasmtime_test(wasm_features(reference_types))]
fn epoch_callback_panic_keeps_callback_and_roots(config: &mut Config) -> Result<()> {
    let engine = build_engine(config)?;
    let module = Module::new(&engine, "(module (func (export \"run\") (loop br 0)))")?;
    let mut store = Store::new(&engine, None::<Rooted<ExternRef>>);
    store.set_epoch_deadline(1);
    store.epoch_deadline_callback(|mut state| {
        let mut cx = state.epoch_context_mut().unwrap();
        if cx.data().is_some() {
            return Err(format_err!("the callback ran again"));
        }
        let made = ExternRef::new(&mut cx, 42u32)?;
        *cx.data_mut() = Some(made);
        panic!("the callback panicked");
    });
    let run =
        Instance::new(&mut store, &module, &[])?.get_typed_func::<(), ()>(&mut store, "run")?;
    engine.increment_epoch();
    let panicked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let _ = run.call(&mut store, ());
    }));
    assert!(panicked.is_err(), "the panic reached the caller");
    let made = store.data().expect("the callback ran");
    assert!(made.data(&store).is_ok(), "the root was released");
    store.set_epoch_deadline(1);
    engine.increment_epoch();
    let error = run.call(&mut store, ()).unwrap_err();
    assert!(
        format!("{error:?}").contains("the callback ran again"),
        "{error:?}"
    );
    Ok(())
}

/// When the callback installs a nested callback and then panics, the store
/// puts the original callback back: it handles the next deadline, not the
/// nested one.
#[wasmtime_test]
fn epoch_callback_panic_replaces_nested_callback(config: &mut Config) -> Result<()> {
    let engine = build_engine(config)?;
    let module = Module::new(&engine, "(module (func (export \"run\") (loop br 0)))")?;
    let mut store = Store::new(&engine, 0usize);
    store.set_epoch_deadline(1);
    store.epoch_deadline_callback(|mut state| {
        *state.data_mut() += 1;
        if *state.data() == 2 {
            return Err(format_err!("the original callback ran"));
        }
        let mut cx = state.epoch_context_mut().unwrap();
        cx.epoch_deadline_callback(|_| Err(format_err!("the nested callback ran")));
        panic!("the callback panicked");
    });
    let run =
        Instance::new(&mut store, &module, &[])?.get_typed_func::<(), ()>(&mut store, "run")?;
    engine.increment_epoch();
    let panicked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let _ = run.call(&mut store, ());
    }));
    assert!(panicked.is_err(), "the panic reached the caller");
    assert_eq!(*store.data(), 1);
    store.set_epoch_deadline(1);
    engine.increment_epoch();
    let error = run.call(&mut store, ()).unwrap_err();
    assert!(
        format!("{error:?}").contains("the original callback ran"),
        "{error:?}"
    );
    assert_eq!(*store.data(), 2);
    Ok(())
}

/// The exception that escapes the callback is freed, not only taken out of
/// the pending slot: its payload's host data is dropped by a collection.
///
/// Under the deferred reference-counting collector only: the release checked
/// here gives back the pending slot's counted reference, which only a
/// reference-counting collector needs. The copying collector frees the
/// unreachable exception whether or not it was released (a build without
/// the release passes under it), and the null collector frees nothing.
#[wasmtime_test(
    collectors(DeferredReferenceCounting),
    wasm_features(exceptions, reference_types)
)]
fn epoch_callback_escaping_exception_is_freed(config: &mut Config) -> Result<()> {
    struct SetOnDrop(Arc<AtomicBool>);
    impl Drop for SetOnDrop {
        fn drop(&mut self) {
            self.0.store(true, Ordering::SeqCst);
        }
    }

    let engine = build_engine(config)?;
    let throwing = Module::new(
        &engine,
        "
        (module
            (import \"\" \"payload\" (global $p (mut externref)))
            (tag $t (param externref))
            (func $start (throw $t (global.get $p)))
            (start $start))
        ",
    )?;
    let module = Module::new(&engine, "(module (func (export \"run\") (loop br 0)))")?;
    let dropped = Arc::new(AtomicBool::new(false));
    let mut store = Store::new(&engine, false);
    let global = {
        let mut scope = RootScope::new(&mut store);
        let payload = ExternRef::new(&mut scope, SetOnDrop(dropped.clone()))?;
        Global::new(
            &mut scope,
            GlobalType::new(ValType::EXTERNREF, Mutability::Var),
            payload.into(),
        )?
    };
    store.set_epoch_deadline(1);
    store.epoch_deadline_callback(move |mut state| {
        let mut cx = state.epoch_context_mut().unwrap();
        *cx.data_mut() = true;
        cx.set_epoch_deadline(1);
        let mut linker = Linker::new(cx.engine());
        linker.define(&mut cx, "", "payload", global)?;
        linker.instantiate(&mut cx, &throwing)?;
        Ok(UpdateDeadline::Interrupt)
    });
    let run =
        Instance::new(&mut store, &module, &[])?.get_typed_func::<(), ()>(&mut store, "run")?;
    engine.increment_epoch();
    let error = run.call(&mut store, ()).unwrap_err();
    assert!(*store.data(), "the callback ran");
    assert!(
        format!("{error:?}").contains("let a wasm exception escape"),
        "{error:?}"
    );
    // The global still holds the payload: a collection keeps it.
    store.gc(None)?;
    assert!(
        !dropped.load(Ordering::SeqCst),
        "the payload was freed while the global held it"
    );
    global.set(&mut store, Val::ExternRef(None))?;
    store.gc(None)?;
    assert!(
        dropped.load(Ordering::SeqCst),
        "the escaped exception was not freed"
    );
    Ok(())
}
