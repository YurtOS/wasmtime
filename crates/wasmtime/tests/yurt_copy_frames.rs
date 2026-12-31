//! `Config::yurt_copy_frames`.

#![cfg(all(
    unix,
    feature = "cranelift",
    any(target_arch = "x86_64", target_arch = "aarch64")
))]

use object::{Object as _, ObjectSection as _, ObjectSymbol as _};
use std::collections::BTreeMap;
use std::mem;
use std::sync::{Mutex, mpsc::Receiver, mpsc::channel};
use std::time::Duration;
use target_lexicon::HOST;
use wasmtime::*;
use wasmtime_environ::obj::ELF_WASMTIME_YURT_SUSPEND;
use wasmtime_environ::yurt_suspend::{Op, OpKind, Place, Table, Type};

#[path = "yurt_copy_frames/harness.rs"]
mod harness;
use harness::*;
#[path = "yurt_copy_frames/vectors.rs"]
mod vectors;

#[track_caller]
fn refused(config: &Config, reason: &str) {
    let error = Engine::new(config).err().expect("accepted").to_string();
    assert!(error.contains(reason), "`{reason}` is not in: {error}");
}

#[test]
fn settings() {
    let mut config = Config::new();
    config.yurt_copy_frames(true);
    Engine::new(&config).unwrap();
    config.compiler_inlining(Inlining::Yes);
    refused(&config, "cannot enable compiler inlining");
    config.compiler_inlining(Inlining::No);
    Engine::new(&config).unwrap();

    config.native_unwind_info(true);
    refused(&config, "no native unwind information");
    config.native_unwind_info(false);
    let engine = Engine::new(&config).unwrap();
    assert_eq!(engine.get_native_unwind_info(), Some(false));

    config.guest_debug(true);
    refused(&config, "not supported with guest debugging");
    config.guest_debug(false);

    config.rr(Some(RrConfig::Recording));
    if cfg!(feature = "rr") {
        refused(&config, "not supported with recording or replaying");
    }
    config.rr(None);

    config.wasm_stack_switching(true);
    if Engine::new(&Config::new().wasm_stack_switching(true)).is_ok() {
        refused(&config, "not supported with stack switching");
    }
    config.wasm_stack_switching(false);

    if cfg!(feature = "winch") {
        config.strategy(Strategy::Winch);
        refused(&config, "not supported with Winch");
        config.strategy(Strategy::Cranelift);
    }

    config.target("x86_64-pc-windows-msvc").unwrap();
    refused(&config, "not supported on Windows");
    config.target("riscv64gc-unknown-linux-gnu").unwrap();
    refused(&config, "not supported on riscv64");
}

/// Copies at every pause, and checks that each continuation is the one of a
/// real unwind and gives the same result, whoever rewinds it.
fn copies([module, stock]: &[Module; 2]) {
    for (name, pauses, dead) in CALLS {
        let expected = Guest::new(stock).call(name, 5).unwrap();
        for pause in 0..pauses {
            let unwound = Guest::new(stock).suspend(name, 5, pause);
            let dead = dead[pause as usize];
            let mut guest = Guest::new(module);
            let bytes = guest.copy(name, 5, pause, usize::MAX).unwrap();
            assert!(same(&bytes, &unwound, dead), "{name} at {pause}: {bytes:?}");
            // The guest can be used after that.
            assert_eq!(guest.call(name, 5).unwrap(), expected);

            let suspended = unwound.with_frames(&bytes);
            for module in [module, stock] {
                let result = Guest::new(module).resume(name, &suspended).unwrap();
                assert_eq!(result, expected, "{name} at {pause}");
            }

            // The rebuilt frames are suspended again, at this pause and the
            // next ones. Zeros were restored for what nothing reads.
            for again in pause..pauses {
                let mut guest = Guest::new(module);
                guest.start_rewind(&suspended);
                let bytes = guest.copy(name, -1, again - pause, usize::MAX).unwrap();
                let unwound = Guest::new(stock).suspend(name, 5, again);
                let dead = CALLS.iter().find(|call| call.0 == name).unwrap().2;
                assert!(same(&bytes, &unwound, dead[again as usize]));
                let mut guest = Guest::new(stock);
                guest.start_rewind(&suspended);
                let unwound = guest.suspend(name, -1, again - pause);
                assert!(same(&bytes, &unwound, dead[again as usize]));
            }
        }
    }
}

#[test]
fn copied_frames_are_those_of_an_unwind() {
    copies(&modules());
    copies(&modules_of(&with_handler()));
}

/// The kernel always has epoch checks on.
#[test]
fn frames_with_epoch_checks_are_copied() {
    copies(&[true, false].map(|copy_frames| {
        let engine = Engine::new(config(copy_frames).epoch_interruption(true)).unwrap();
        Module::new(&engine, GUEST).unwrap()
    }));
}

#[test]
fn a_stock_continuation_rewinds() {
    rewinds(modules());
    rewinds(modules_of(&with_handler()));
}

fn rewinds([module, stock]: [Module; 2]) {
    for name in ["leaf", "direct", "indirect", "imported"] {
        let expected = Guest::new(&stock).call(name, 5).unwrap();
        assert_eq!(Guest::new(&module).call(name, 5).unwrap(), expected);
        let suspended = Guest::new(&stock).suspend(name, 5, 0);
        let mut guest = Guest::new(&module);
        assert_eq!(guest.resume(name, &suspended).unwrap(), expected, "{name}");
        // The state is 0 again, and the next call starts over.
        assert_eq!(guest.call(name, 5).unwrap(), expected);
    }
}

#[test]
fn the_rest_runs_after_a_rewind() {
    let [module, stock] = modules();
    let expected = Guest::new(&stock).call("run", 9).unwrap();
    assert_eq!(Guest::new(&module).call("run", 9).unwrap(), expected);
    for pauses in 0..3 {
        let suspended = Guest::new(&stock).suspend("run", 9, pauses);
        let result = Guest::new(&module).resume("run", &suspended).unwrap();
        assert_eq!(result, expected, "suspended at pause {pauses}");
    }
}

#[test]
fn a_loaded_module_rewinds() {
    let [module, stock] = modules();
    let expected = Guest::new(&stock).call("run", 3).unwrap();
    let suspended = Guest::new(&stock).suspend("run", 3, 1);
    let bytes = module.serialize().unwrap();
    // Safety: these are the bytes of a module.
    let loaded = unsafe { Module::deserialize(module.engine(), &bytes).unwrap() };
    let result = Guest::new(&loaded).resume("run", &suspended).unwrap();
    assert_eq!(result, expected);
    // Safety: as before.
    assert!(unsafe { Module::deserialize(stock.engine(), &bytes) }.is_err());
}

#[test]
fn both_forms_trap_alike() {
    let [module, stock] = modules();
    let trap = |result: Result<i32>| {
        let error = result.unwrap_err();
        let frames = error.downcast_ref::<WasmBacktrace>().unwrap().frames();
        let frames: Vec<_> = frames
            .iter()
            .map(|frame| {
                let name = frame.func_name().unwrap().to_string();
                (frame.func_index(), name, frame.func_offset().unwrap())
            })
            .collect();
        (*error.downcast_ref::<Trap>().unwrap(), frames)
    };
    let expected = trap(Guest::new(&stock).call("trap", 2));
    assert_eq!(expected.0, Trap::IntegerDivisionByZero);
    assert_eq!(expected.1.len(), 1);
    assert_eq!(trap(Guest::new(&module).call("trap", 2)), expected);
    let suspended = Guest::new(&stock).suspend("trap", 2, 0);
    let rewound = Guest::new(&module).resume("trap", &suspended);
    assert_eq!(trap(rewound), expected);
}

#[track_caller]
fn no_stock_form(result: Result<i32>, frames: &[&str]) {
    let error = result.unwrap_err();
    assert_eq!(error.downcast_ref(), Some(&Trap::NoStockForm));
    let trace = error.downcast_ref::<WasmBacktrace>();
    let trace = trace.map_or(&[][..], |trace| trace.frames());
    let names: Vec<_> = trace.iter().map(|f| f.func_name().unwrap()).collect();
    assert_eq!(names, frames);
}

#[test]
fn a_function_that_was_not_suspended_does_not_rewind() {
    let [module, stock] = modules();
    let suspended = Guest::new(&stock).suspend("indirect", 5, 0);

    // The host calls it.
    let mut guest = Guest::new(&module);
    guest.start_rewind(&suspended);
    no_stock_form(guest.call("plain", 5), &[]);

    // It is in the table now.
    let mut guest = Guest::new(&module);
    let instance = guest.store.data().guests[0];
    let plain = instance.get_func(&mut guest.store, "plain");
    let table = instance.get_table(&mut guest.store, "table").unwrap();
    table.set(&mut guest.store, 0, plain.into()).unwrap();
    no_stock_form(guest.resume("indirect", &suspended), &["indirect"]);

    // A function that never suspends is imported.
    let suspended = Guest::new(&stock).suspend("imported", 5, 0);
    let mut guest = Guest::new(&module);
    let second = guest.store.data().guests[1];
    let pause = Func::wrap(&mut guest.store, pause);
    let plain = second.get_func(&mut guest.store, "plain").unwrap();
    let first = Instance::new(&mut guest.store, &module, &[pause.into(), plain.into()]).unwrap();
    guest.store.data_mut().guests[0] = first;
    no_stock_form(guest.resume("imported", &suspended), &["imported"]);

    // Another module was suspended, in which this one calls it.
    let changed = GUEST.replace("call $leaf\n", "call $plain\n");
    assert_ne!(changed, GUEST);
    let module = Module::new(module.engine(), changed).unwrap();
    let suspended = Guest::new(&stock).suspend("direct", 5, 0);
    no_stock_form(
        Guest::new(&module).resume("direct", &suspended),
        &["direct"],
    );
}

#[test]
fn a_rewind_calls_the_host() {
    let [module, stock] = modules();
    let suspended = Guest::new(&stock).suspend("indirect", 5, 0);
    let mut guest = Guest::new(&module);
    let pause = Func::wrap(&mut guest.store, pause);
    let instance = guest.store.data().guests[0];
    let table = instance.get_table(&mut guest.store, "table").unwrap();
    table.set(&mut guest.store, 0, pause.into()).unwrap();
    // The host is called instead of `leaf`, whose frame nothing reads then.
    guest.start_rewind(&suspended);
    guest.call("indirect", -1).unwrap();
    assert!(!guest.store.data().rewinding);
}

/// In a component, the compiler knows which function an import is.
#[test]
#[cfg(feature = "component-model")]
fn a_known_import_does_not_rewind() {
    use wasmtime::component::{Component, Linker};

    // A continuation of `imported` with a zero for each value.
    let continuation = [DATA + 64, DATA + 128].map(i32::to_le_bytes).concat();
    let continuation = continuation.iter().map(|byte| format!("\\{byte:02x}"));
    let continuation: String = continuation.collect();
    let custom = "(@custom ";
    assert_eq!(GUEST.matches(custom).count(), 1);
    let guest = GUEST.replace(
        custom,
        &format!("(data (i32.const {DATA}) \"{continuation}\") {custom}"),
    );
    // The fields of the module, without its header.
    let (_, guest) = guest.split_once("\n(module\n").unwrap();
    let (guest, _) = guest.rsplit_once(')').unwrap();
    let component = format!(
        r#"(component
            (import "pause" (func $pause (param "x" s32) (result s32)))
            (core func $pause (canon lower (func $pause)))
            (core module $callee {guest})
            (core module $caller {guest})
            (core instance $callee (instantiate $callee (with "host" (instance
                (export "pause" (func $pause))
                (export "next" (func $pause))))))
            (core instance $caller (instantiate $caller (with "host" (instance
                (export "pause" (func $pause))
                (export "next" (func $callee "plain"))))))
            (func (export "start-rewind") (param "data" s32)
                (canon lift (core func $caller "asyncify_start_rewind")))
            (func (export "imported") (param "x" s32) (result s32)
                (canon lift (core func $caller "imported")))
            (func (export "start-rewind-lowered") (param "data" s32)
                (canon lift (core func $callee "asyncify_start_rewind")))
            (func (export "lowered") (param "x" s32) (result s32)
                (canon lift (core func $callee "imported")))
        )"#,
    );
    let engine = Engine::new(&config(true)).unwrap();
    let component = Component::new(&engine, component).unwrap();
    let mut linker = Linker::new(&engine);
    let pause = |_: StoreContextMut<'_, ()>, (x,): (i32,)| Ok((x,));
    linker.root().func_wrap("pause", pause).unwrap();
    let mut store = Store::new(&engine, ());
    let instance = linker.instantiate(&mut store, &component).unwrap();
    let imported = instance.get_typed_func::<(i32,), (i32,)>(&mut store, "imported");
    let imported = imported.unwrap();
    assert_eq!(imported.call(&mut store, (5,)).unwrap(), (7 ^ 5,));
    let start = instance.get_typed_func::<(i32,), ()>(&mut store, "start-rewind");
    start.unwrap().call(&mut store, (DATA,)).unwrap();
    let result = imported.call(&mut store, (5,));
    no_stock_form(result.map(|(x,)| x), &["imported"]);

    // What the component makes of a host function has no form for a rewind.
    let mut store = Store::new(&engine, ());
    let instance = linker.instantiate(&mut store, &component).unwrap();
    let start = instance.get_typed_func::<(i32,), ()>(&mut store, "start-rewind-lowered");
    start.unwrap().call(&mut store, (DATA,)).unwrap();
    let lowered = instance.get_typed_func::<(i32,), (i32,)>(&mut store, "lowered");
    let result = lowered.unwrap().call(&mut store, (5,));
    no_stock_form(result.map(|(x,)| x), &["imported"]);
}

fn leb(mut n: usize) -> Vec<u8> {
    let mut bytes = Vec::new();
    while n >= 0x80 {
        bytes.push(n as u8 | 0x80);
        n >>= 7;
    }
    bytes.push(n as u8);
    bytes
}

/// The module `wat` with its functions `$start_unwind`, `$stop`,
/// `$start_rewind` and `$get`, the first of which is function `first`, and the
/// records of `functions` in Zstandard blocks: the type of each and its bytes.
fn with_records(wat: &str, first: u8, functions: &[(u32, usize, &[u8])]) -> Vec<u8> {
    let controls = r#"
        (global $state (mut i32) (i32.const 0))
        (global $data (mut i32) (i32.const 0))
        (func $start_unwind (export "asyncify_start_unwind") (param i32)
            (global.set $state (i32.const 1)))
        (func $stop (export "asyncify_stop_unwind") (export "asyncify_stop_rewind")
            (global.set $state (i32.const 0)))
        (func $start_rewind (export "asyncify_start_rewind") (param i32)
            (global.set $state (i32.const 2)))
        (func $get (export "asyncify_get_state") (result i32) (global.get $state))"#;
    let mut wasm = wat::parse_str(wat.replace("(controls)", controls)).unwrap();
    // The two globals, and the controls in the order of the section.
    let head = [0, 1, first + 3, first, first + 1, first + 2, first + 1];
    let mut blocks = vec![(0, head.len(), &head[..])];
    blocks.extend(functions);
    let size: usize = blocks.iter().map(|(_, size, _)| size).sum();

    let name = b"yurt.asyncify-recipes";
    let mut section = leb(name.len());
    section.extend(name);
    section.push(4);
    section.extend([0; 32]);
    section.extend(leb(size));
    // The size of the frame's content is in four bytes, and its window is 8 MiB.
    section.extend([0x28, 0xb5, 0x2f, 0xfd, 0x80, 0x68]);
    section.extend(u32::try_from(size).unwrap().to_le_bytes());
    for (i, (kind, size, bytes)) in blocks.iter().enumerate() {
        let last = u32::from(i + 1 == blocks.len());
        let header = last | kind << 1 | (*size as u32) << 3;
        section.extend(&header.to_le_bytes()[..3]);
        section.extend(*bytes);
    }
    wasm.push(0);
    wasm.extend(leb(section.len()));
    wasm.extend(section);
    wasm
}

/// What a host function got at each of its calls, and what the other one does.
#[derive(Default)]
struct Copies {
    limit: usize,
    results: Vec<Result<Vec<u8>, CopyRefusal>>,
    back: Option<fn(Caller<'_, Copies>) -> Result<()>>,
}

impl Copies {
    fn copy(mut caller: Caller<'_, Copies>) {
        let result = caller.yurt_copy_frames(caller.data().limit);
        caller.data_mut().results.push(result);
    }
}

fn refusals() -> (Store<Copies>, Instance) {
    let (mut store, module, imports) = refusals_with(|store| Func::wrap(store, Copies::copy));
    let instance = Instance::new(&mut store, &module, &imports).unwrap();
    (store, instance)
}

fn refusals_with(
    copy: impl FnOnce(&mut Store<Copies>) -> Func,
) -> (Store<Copies>, Module, [Extern; 2]) {
    let wat = r#"(module
        (import "host" "copy" (func $copy))
        (import "host" "back" (func $back))
        (controls)
        (export "copy" (func $copy))
        (func $good (export "good") (call $copy))
        (func (export "second call") (call $back) (call $copy))
        (func (export "no records") (call $good))
        (func (export "back") (call $back)))"#;
    // Functions 6, 7 and 9 have a record, each of the first call.
    let record = |function, calls| [function, calls, 1, 0, 1, 0x41, 0, 4];
    let records = [&[3][..], &record(6, 1), &record(7, 2), &record(9, 1)].concat();
    let wasm = with_records(wat, 2, &[(0, records.len(), &records)]);
    let module = Module::new(&engines()[0], wasm).unwrap();
    let limit = 4;
    let mut store = Store::new(
        module.engine(),
        Copies {
            limit,
            ..Default::default()
        },
    );
    let copy = copy(&mut store);
    let back = Func::wrap(&mut store, |mut caller: Caller<'_, Copies>| {
        match caller.data_mut().back.take() {
            Some(back) => back(caller),
            None => Ok(()),
        }
    });
    (store, module, [copy.into(), back.into()])
}

#[test]
fn copying_is_refused() {
    let (mut store, instance) = refusals();
    let mut check = |name: &str, back, expected: Result<&[u8], CopyRefusal>| {
        store.data_mut().back = back;
        let call = |store: &mut Store<Copies>, name: &str| {
            let function = instance.get_func(&mut *store, name).unwrap();
            function.call(&mut *store, &[], &mut []).unwrap();
            store.data_mut().results.pop().unwrap()
        };
        let result = call(&mut store, name);
        assert_eq!(result.as_deref(), expected.as_ref().copied(), "{name}");
        assert!(store.data().results.is_empty());
        // The guest ran on, and the next copy succeeds.
        assert_eq!(call(&mut store, "good"), Ok(vec![0; 4]));
    };
    check("good", None, Ok(&[0; 4]));
    let unrecorded = CopyRefusal::UnrecordedCall { function: 7 };
    check("second call", None, Err(unrecorded));
    let no_records = CopyRefusal::NoRecords { function: 8 };
    check("no records", None, Err(no_records));
    check("copy", None, Err(CopyRefusal::NoGuest));

    // The host function that a guest called calls one that copies, or a guest.
    fn call(mut caller: Caller<'_, Copies>, name: &str) -> Result<()> {
        let function = caller.get_export(name).unwrap().into_func().unwrap();
        function.call(&mut caller, &[], &mut [])
    }
    let nested = Err(CopyRefusal::NestedEntry);
    check("back", Some(|caller| call(caller, "copy")), nested);
    check("back", Some(|caller| call(caller, "good")), nested);
    let other: fn(Caller<'_, Copies>) -> Result<()> = |mut caller| {
        let (mut store, instance) = refusals();
        let good = instance.get_func(&mut store, "good").unwrap();
        good.call(&mut store, &[], &mut [])?;
        let results = mem::take(&mut store.data_mut().results);
        caller.data_mut().results = results;
        Ok(())
    };
    check("back", Some(other), Err(CopyRefusal::OtherStore));

    store.data_mut().limit = 3;
    let good = instance.get_func(&mut store, "good").unwrap();
    good.call(&mut store, &[], &mut []).unwrap();
    assert_eq!(store.data().results, [Err(CopyRefusal::TooLarge)]);
}

/// The activations on a stack are known to its own thread only, so the copy
/// cannot see from another one that the guest was entered twice.
#[test]
fn another_thread_is_refused() {
    let (mut store, module, imports) = refusals_with(|store| {
        Func::wrap(store, |caller: Caller<'_, Copies>| {
            std::thread::scope(|scope| scope.spawn(|| Copies::copy(caller)).join().unwrap());
        })
    });
    let instance = Instance::new(&mut store, &module, &imports).unwrap();
    for name in ["back", "good"] {
        store.data_mut().back = Some(|mut caller| {
            let good = caller.get_export("good").unwrap().into_func().unwrap();
            good.call(&mut caller, &[], &mut [])
        });
        let function = instance.get_func(&mut store, name).unwrap();
        function.call(&mut store, &[], &mut []).unwrap();
        let results = mem::take(&mut store.data_mut().results);
        assert_eq!(results, [Err(CopyRefusal::OtherThread)], "{name}");
    }
}

fn stack() -> usize {
    let here = 0;
    core::ptr::from_ref(core::hint::black_box(&here)).addr()
}

/// Waits for the other thread. The two use each other's `Caller`, so if one
/// fails, neither may go on, and not unwind either.
fn receive<T>(from: &Receiver<T>) -> T {
    from.recv_timeout(Duration::from_secs(60))
        .unwrap_or_else(|error| {
            eprintln!("the other thread: {error}");
            std::process::abort()
        })
}

/// Runs it on a new thread. The guest keeps the stack limit of its first entry,
/// so its second one, on the calling thread, needs a higher stack.
fn on_a_stack_below(above: usize, tries: usize, run: Box<dyn FnOnce() + Send + '_>) {
    if stack() < above {
        return run();
    }
    assert!(tries > 0, "no thread has a lower stack");
    std::thread::scope(|scope| {
        scope.spawn(|| on_a_stack_below(above, tries - 1, run));
    });
}

/// The host function that a guest called calls another one, which gives its
/// `Caller` to a thread that enters the guest. Nothing on that thread, and no
/// exit from the guest, shows the frames of the first one.
#[test]
fn a_guest_that_another_thread_entered_first_is_refused() {
    let (send_outer, outer) = channel::<usize>();
    let (send_good, good) = channel::<Func>();
    let (send_left, left) = channel::<()>();
    let left = Mutex::new(left);
    let first = move || {
        let (mut store, module, mut imports) =
            refusals_with(|store| Func::wrap(store, Copies::copy));
        let lends = Func::wrap(&mut store, move |mut caller: Caller<'_, Copies>| {
            send_outer.send(&raw mut caller as usize).unwrap();
            receive(&left.lock().unwrap());
        });
        let back = Func::wrap(&mut store, move |mut caller: Caller<'_, Copies>| {
            let good = caller.get_export("good").unwrap().into_func().unwrap();
            send_good.send(good).unwrap();
            lends.call(&mut caller, &[], &mut []).unwrap();
        });
        imports[1] = back.into();
        let instance = Instance::new(&mut store, &module, &imports).unwrap();
        let back = instance.get_func(&mut store, "back").unwrap();
        back.call(&mut store, &[], &mut []).unwrap();
        assert_eq!(store.data().results, [Err(CopyRefusal::OtherThread)]);
    };
    let above = stack();
    std::thread::scope(|scope| {
        scope.spawn(move || on_a_stack_below(above, 100, Box::new(first)));
        let caller = receive(&outer);
        // Safety: the other thread waits.
        let caller = unsafe { &mut *(caller as *mut Caller<'_, Copies>) };
        receive(&good).call(caller, &[], &mut []).unwrap();
        send_left.send(()).unwrap();
    });
}

/// The thread that copies has entered the guest, but another one did so last.
#[test]
fn a_thread_that_did_not_enter_last_is_refused() {
    // Each sends the address of its `Caller`, and waits while the other has it.
    let (send_outer, outer) = channel::<usize>();
    let (send_inner, inner) = channel::<usize>();
    let (send_copied, copied) = channel::<()>();
    let (send_left, left) = channel::<()>();
    let (inner, copied, left) = (Mutex::new(inner), Mutex::new(copied), Mutex::new(left));
    let first = move || {
        let (mut store, module, mut imports) = refusals_with(|store| {
            Func::wrap(store, move |mut caller: Caller<'_, Copies>| {
                send_inner.send(&raw mut caller as usize).unwrap();
                receive(&copied.lock().unwrap());
            })
        });
        let back = Func::wrap(&mut store, move |mut caller: Caller<'_, Copies>| {
            send_outer.send(&raw mut caller as usize).unwrap();
            let inner = receive(&inner.lock().unwrap());
            // Safety: the other thread waits.
            let inner = unsafe { &mut *(inner as *mut Caller<'_, Copies>) };
            let result = inner.yurt_copy_frames(4);
            inner.data_mut().results.push(result);
            send_copied.send(()).unwrap();
            receive(&left.lock().unwrap());
        });
        imports[1] = back.into();
        let instance = Instance::new(&mut store, &module, &imports).unwrap();
        let back = instance.get_func(&mut store, "back").unwrap();
        back.call(&mut store, &[], &mut []).unwrap();
        assert_eq!(store.data().results, [Err(CopyRefusal::OtherThread)]);
    };
    let above = stack();
    std::thread::scope(|scope| {
        scope.spawn(move || on_a_stack_below(above, 100, Box::new(first)));
        let caller = receive(&outer);
        // Safety: the other thread waits.
        let caller = unsafe { &mut *(caller as *mut Caller<'_, Copies>) };
        let good = caller.get_export("good").unwrap().into_func().unwrap();
        good.call(caller, &[], &mut []).unwrap();
        send_left.send(()).unwrap();
    });
}

/// Nothing can continue the start function of a module.
#[test]
fn a_start_function_is_refused() {
    // The start function calls the host, with a record and without one, or is
    // the host's.
    let recorded = r#"(module
        (import "host" "copy" (func $copy))
        (controls)
        (func $start (call $copy))
        (start $start))"#;
    let record = [1, 5, 1, 1, 0, 1, 0x41, 0, 4];
    let recorded = with_records(recorded, 1, &[(0, record.len(), &record)]);
    let unrecorded = r#"(module
        (import "host" "copy" (func $copy))
        (func $start (call $copy))
        (start $start))"#;
    let host = r#"(module (import "host" "copy" (func $copy)) (start $copy))"#;
    let engine = &engines()[0];
    for (wasm, expected) in [
        (&recorded[..], CopyRefusal::StartFunction),
        (
            unrecorded.as_bytes(),
            CopyRefusal::NoRecords { function: 1 },
        ),
        (host.as_bytes(), CopyRefusal::StartFunction),
    ] {
        let module = Module::new(engine, wasm).unwrap();
        let limit = 100;
        let mut store = Store::new(
            engine,
            Copies {
                limit,
                ..Default::default()
            },
        );
        let copy = Func::wrap(&mut store, Copies::copy);
        Instance::new(&mut store, &module, &[copy.into()]).unwrap();
        assert_eq!(store.data().results, [Err(expected)]);
    }
}

/// Two guests on fibers of one thread, each of which is left while its host
/// function waits.
#[tokio::test]
#[cfg(feature = "async")]
async fn fibers() {
    async fn run(name: &str, expected: Result<Vec<u8>, CopyRefusal>) {
        let (mut store, module, imports) = refusals_with(|store| {
            Func::wrap_async(store, |caller: Caller<'_, Copies>, (): ()| {
                Box::new(async move {
                    tokio::task::yield_now().await;
                    Copies::copy(caller);
                    tokio::task::yield_now().await;
                })
            })
        });
        let instance = Instance::new_async(&mut store, &module, &imports).await;
        let function = instance.unwrap().get_func(&mut store, name).unwrap();
        for _ in 0..3 {
            function.call_async(&mut store, &[], &mut []).await.unwrap();
        }
        assert_eq!(store.data().results, vec![expected; 3]);
    }
    let refused = CopyRefusal::NoRecords { function: 8 };
    tokio::join!(
        run("good", Ok(vec![0; 4])),
        run("no records", Err(refused)),
        run("good", Ok(vec![0; 4])),
    );
}

/// A module that is not Asyncified is between two guests that are.
#[test]
fn an_ordinary_module_is_refused() {
    let [module, _] = modules();
    let ordinary = Module::new(module.engine(), ORDINARY).unwrap();
    let refusal = between(&module, &ordinary).copy("imported", 5, 0, usize::MAX);
    assert_eq!(refusal, Err(CopyRefusal::NoRecords { function: 1 }));
}

/// The module between them made a tail call and has no frame. Then nobody sees
/// that it was there, but a rewind that gets to it does not run it.
#[test]
fn a_hidden_function_does_not_rewind() {
    let [module, stock] = modules();
    let wat = r#"(module
        (import "guest" "leaf" (func $leaf (param i32) (result i32)))
        (func (export "g") (param i32) (result i32)
            (return_call $leaf (local.get 0))))"#;
    let hidden = Module::new(module.engine(), wat).unwrap();
    let mut guest = between(&module, &hidden);
    let copied = guest.copy("imported", 5, 0, usize::MAX).unwrap();
    let unwound = Guest::new(&stock).suspend("imported", 5, 0);
    assert!(same(&copied, &unwound, &[24]));
    let result = between(&module, &hidden).resume("imported", &unwound.with_frames(&copied));
    no_stock_form(result, &["imported"]);
}

/// The host calls the function that makes the tail call. A rewind would run it
/// from its start.
#[test]
fn a_hidden_function_at_the_entry_is_refused() {
    let wat = r#"(module
        (import "guest" "f" (func $f))
        (func (export "f") (return_call $f)))"#;
    let (mut store, instance) = refusals();
    let hidden = Module::new(store.engine(), wat).unwrap();
    // It calls the host's function, and one with a record.
    for name in ["copy", "good"] {
        let callee = instance.get_func(&mut store, name).unwrap();
        let outer = Instance::new(&mut store, &hidden, &[callee.into()]).unwrap();
        let function = outer.get_typed_func::<(), ()>(&mut store, "f").unwrap();
        function.call(&mut store, ()).unwrap();
        let results = std::mem::take(&mut store.data_mut().results);
        assert_eq!(
            results,
            [Err(CopyRefusal::NoRecords { function: 1 })],
            "{name}"
        );
    }
}

/// A guest whose first instance calls the second through `ordinary`.
fn between(module: &Module, ordinary: &Module) -> Guest {
    let mut guest = Guest::new(module);
    let second = guest.store.data().guests[1];
    let leaf = second.get_func(&mut guest.store, "leaf").unwrap();
    let ordinary = Instance::new(&mut guest.store, ordinary, &[leaf.into()]).unwrap();
    let between = ordinary.get_func(&mut guest.store, "g").unwrap();
    let pause = Func::wrap(&mut guest.store, pause);
    let imports = [pause.into(), between.into()];
    let first = Instance::new(&mut guest.store, module, &imports).unwrap();
    guest.store.data_mut().guests[0] = first;
    guest
}

#[test]
fn every_byte_counts() {
    let [module, stock] = modules();
    let frames = Guest::new(&stock).suspend("run", 5, 0).frames().len();
    let mut guest = Guest::new(&module);
    for limit in 0..frames {
        let copied = guest.copy("run", 5, 0, limit);
        assert_eq!(copied, Err(CopyRefusal::TooLarge), "{limit}");
    }
    assert_eq!(guest.copy("run", 5, 0, frames).unwrap().len(), frames);
}

#[test]
#[should_panic(expected = "is not enabled")]
fn the_setting_is_needed() {
    let [_, stock] = modules();
    let _ = Guest::new(&stock).copy("leaf", 5, 0, usize::MAX);
}

/// The result of a call survives a collection.
#[test]
#[cfg(feature = "gc-drc")]
fn a_stock_form_keeps_references() {
    let wat = r#"(module
        (import "host" "start" (func $start))
        (import "host" "collect" (func $collect))
        (import "host" "make" (func $make (param i32) (result externref)))
        (import "host" "read" (func $read (param externref) (result i32)))
        (controls)
        (func $callee (param i32) (result externref)
            (call $collect)
            (call $make (local.get 0)))
        (func (export "run") (param i32) (result i32)
            (call $start)
            (call $callee (local.get 0))
            (call $collect)
            ;; These take the place of what was collected.
            (drop (call $make (i32.const 90)))
            (drop (call $make (i32.const 91)))
            (call $read)))"#;
    // Both functions have one record: of the first call, with its number.
    let records = [2, 8, 2, 1, 0, 1, 0x41, 0, 4, 9, 6, 1, 0, 1, 0x41, 0, 4];
    let wasm = with_records(wat, 4, &[(0, records.len(), &records)]);
    let mut config = config(true);
    config.collector(Collector::DeferredReferenceCounting);
    let module = Module::new(&Engine::new(&config).unwrap(), wasm).unwrap();
    // The host enters `run` in its stock form, which then calls `$callee` in
    // the fast or in the stock form.
    for rewound in [true, false] {
        let mut store = Store::new(module.engine(), ());
        let start = Func::wrap(&mut store, move |mut caller: Caller<'_, ()>| {
            if rewound {
                let stop = caller.get_export("asyncify_stop_rewind").unwrap();
                let stop = stop.into_func().unwrap();
                stop.call(&mut caller, &[], &mut [])?;
            }
            Ok(())
        });
        let collect = Func::wrap(&mut store, |mut caller: Caller<'_, ()>| caller.gc(None));
        let make = Func::wrap(&mut store, |mut caller: Caller<'_, ()>, x: i32| {
            ExternRef::new(&mut caller, x).map(Some)
        });
        let read = |caller: Caller<'_, ()>, x: Option<Rooted<ExternRef>>| -> Result<i32> {
            let data = x.unwrap().data(&caller)?.unwrap();
            Ok(*data.downcast_ref().unwrap())
        };
        let read = Func::wrap(&mut store, read);
        let imports = [start.into(), collect.into(), make.into(), read.into()];
        let instance = Instance::new(&mut store, &module, &imports).unwrap();
        control(&mut store, instance, "asyncify_start_rewind", Some(DATA)).unwrap();
        let run = instance.get_typed_func::<i32, i32>(&mut store, "run");
        assert_eq!(run.unwrap().call(&mut store, 7).unwrap(), 7, "{rewound}");
    }
}

#[test]
fn a_small_module_cannot_fill_the_memory() {
    // Local 126 is computed from the argument, and one call saves it again
    // and again. The local's index is the byte of its type, `i64`.
    let step = "i64.const 0x7edcba9876543211 i64.mul i64.const 0x7edcba9876543211 i64.xor";
    let wat = format!(
        r#"(module
            (import "host" "pause" (func $pause))
            (controls)
            (func (export "f") (param i64) (result i64) (local {})
                local.get 0 {} local.set 126
                (call $pause)
                (local.get 126)))"#,
        "i64 ".repeat(126),
        format!("{step} ").repeat(4),
    );
    let compile = |writes: usize, padding: usize| {
        let head = [&[1, 5, 1, 1, 0][..], &leb(writes)].concat();
        let cursor = leb(8 * writes);
        let mut blocks = vec![(0, head.len(), &head[..])];
        let mut left = 2 * writes;
        while left > 0 {
            let size = left.min(128 << 10);
            blocks.push((1, size, &[0x7e]));
            left -= size;
        }
        blocks.push((0, cursor.len(), &cursor));
        let mut wasm = with_records(&wat, 1, &blocks);
        assert!(wasm.len() < 2000);
        // A custom section without a name.
        wasm.push(0);
        wasm.extend(leb(1 + padding));
        wasm.resize(wasm.len() + 1 + padding, 0);
        let engine = Engine::new(&config(true)).unwrap();
        engine.precompile_module(&wasm)
    };
    compile(80_000, 0).unwrap();
    // Each of the two forms alone would do.
    let error = format!("{:?}", compile(100_000, 0).err().expect("accepted"));
    assert!(error.contains("save takes more than"), "{error}");
    // A larger module may take more.
    compile(100_000, 256 << 10).unwrap();
}

/// The code of each function, and the suspend section.
fn compile(wat: &str, copy_frames: bool) -> (BTreeMap<String, Vec<u8>>, Option<Vec<u8>>) {
    let engine = Engine::new(&config(copy_frames)).unwrap();
    let wasm = wat::parse_str(wat).unwrap();
    let elf = engine.precompile_module(&wasm).unwrap();
    let elf = object::File::parse(&*elf).unwrap();
    let text = elf.section_by_name(".text").unwrap().data().unwrap();
    let functions = elf.symbols().filter(|symbol| symbol.size() > 0);
    let functions = functions.map(|symbol| {
        let start = symbol.address() as usize;
        let code = &text[start..start + symbol.size() as usize];
        (symbol.name().unwrap().to_string(), code.to_vec())
    });
    // Registering this is slow, and nothing that copies frames reads it.
    assert_ne!(elf.section_by_name(".eh_frame").is_some(), copy_frames);
    let section = elf.section_by_name(ELF_WASMTIME_YURT_SUSPEND);
    let section = section.map(|section| section.data().unwrap().to_vec());
    (functions.collect(), section)
}

const ORDINARY: &str = r#"(module
    (import "host" "f" (func $f (param i32) (result i32)))
    (func (export "g") (param i32) (result i32)
        (i32.add (call $f (local.get 0)) (local.get 0))))"#;

#[test]
fn only_what_can_suspend_changes() {
    let (fast, section) = compile(ORDINARY, true);
    let (stock, no_section) = compile(ORDINARY, false);
    assert!(section.is_some() && no_section.is_none());
    assert_eq!(
        fast.keys().collect::<Vec<_>>(),
        stock.keys().collect::<Vec<_>>()
    );
    let functions = stock
        .iter()
        .filter(|(name, _)| name.starts_with("wasm[0]::function"));
    let functions: Vec<_> = functions.collect();
    assert_eq!(functions.len(), 1);
    for (name, code) in functions {
        assert_eq!(&fast[name], code, "{name}");
    }

    let (fast, _) = compile(GUEST, true);
    let (stock, _) = compile(GUEST, false);
    for name in ["leaf", "direct", "indirect", "imported", "run", "trap"] {
        let find = |functions: &BTreeMap<String, Vec<u8>>, name: &str| {
            let mut found = functions.iter().filter(|(key, _)| key.ends_with(name));
            let size = found.next().unwrap().1.len();
            assert!(found.next().is_none());
            size
        };
        let name = format!("::{name}");
        // The code that saves and restores is gone.
        assert!(find(&fast, &name) < find(&stock, &name), "{name}");
        find(&fast, &format!("{name}::yurt_stock"));
    }
    // The other one calls the runtime.
    assert_eq!(fast.len(), stock.len() + 6 + 1);
}

#[test]
fn each_call_has_its_values() {
    has_values(GUEST);
    has_values(&with_handler());
}

fn has_values(wat: &str) {
    let engine = Engine::new(&config(true)).unwrap();
    let wasm = wat::parse_str(wat).unwrap();
    let elf = engine.precompile_module(&wasm).unwrap();
    let elf = object::File::parse(&*elf).unwrap();
    let section = elf.section_by_name(ELF_WASMTIME_YURT_SUSPEND).unwrap();
    let table = Table::parse(section.data().unwrap(), HOST.architecture).unwrap();

    // What Binaryen saves, in its order: the call's number comes first. An
    // unread value is a constant here. Those of `leaf` are the number, the
    // argument, the `i64`, the `f64` and one that nothing reads.
    let number = |number| (Type::I32, Some(number));
    let kept = (Type::I32, None);
    let expected = BTreeMap::from([
        (
            "leaf",
            vec![vec![
                number(0),
                kept,
                (Type::I64, None),
                (Type::F64, None),
                number(0),
            ]],
        ),
        ("direct", vec![vec![number(0), kept, number(0)]]),
        ("indirect", vec![vec![number(0), kept, number(0), kept]]),
        ("imported", vec![vec![number(0), kept, kept]]),
        (
            "run",
            vec![
                vec![number(0), kept, number(0), number(0)],
                vec![number(1), kept, kept, number(0)],
                vec![number(2), kept, kept, number(0)],
            ],
        ),
        ("trap", vec![vec![number(0), kept, number(0)]]),
    ]);
    let mut registers = 0;
    for (function, expected) in expected {
        for form in ["", "::yurt_stock"] {
            let name = format!("::{function}{form}");
            let symbol = elf
                .symbols()
                .find(|symbol| symbol.name().unwrap().ends_with(&name))
                .unwrap();
            let mut calls = Vec::new();
            for address in symbol.address()..=symbol.address() + symbol.size() {
                let Some(entry) = table.function(address as u32).unwrap() else {
                    continue;
                };
                let Some(call) = entry.call(address as u32).unwrap() else {
                    continue;
                };
                let call: Vec<_> = call.map(|value| value.unwrap()).collect();
                for value in &call {
                    // Whoever uses such a register has to save it first.
                    if let Place::Register(register) = value.place {
                        assert!(entry.saved().iter().any(|(saved, _)| *saved == register));
                        registers += 1;
                    }
                }
                if name == "::imported" {
                    // It is the argument of the call: `local.get 0` plus 3.
                    let add = Op {
                        kind: OpKind::Iadd,
                        ty: Type::I32,
                        constant: 3,
                        constant_first: false,
                    };
                    assert_eq!(call[2].place, call[1].place);
                    assert_eq!((&call[1].ops[..], &call[2].ops[..]), (&[][..], &[add][..]));
                }
                let values = call.iter().map(|value| {
                    let constant = match value.place {
                        Place::Constant(bits) => Some(bits),
                        _ => None,
                    };
                    (value.ty, constant)
                });
                let values: Vec<_> = values.collect();
                calls.push(values);
            }
            calls.sort_by_key(|values| values[0].1);
            // A stock form makes a direct call in two places.
            let twice = !form.is_empty() && ["direct", "run"].contains(&function);
            let sites = expected
                .iter()
                .flat_map(|call| vec![call.clone(); 1 + usize::from(twice)]);
            assert_eq!(calls, sites.collect::<Vec<_>>(), "{name}");
        }
    }
    assert!(registers > 0);
}
