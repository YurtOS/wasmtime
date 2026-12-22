//! `Config::yurt_copy_frames`.

#![cfg(all(
    unix,
    feature = "cranelift",
    any(target_arch = "x86_64", target_arch = "aarch64")
))]

use object::{Object as _, ObjectSection as _, ObjectSymbol as _};
use std::collections::BTreeMap;
use target_lexicon::HOST;
use wasmtime::*;
use wasmtime_environ::obj::ELF_WASMTIME_YURT_SUSPEND;
use wasmtime_environ::yurt_suspend::{Op, OpKind, Place, Register, Table, Type};

const GUEST: &str = include_str!("yurt_copy_frames/guest.wat");

/// The guest, but `direct` makes its call with an exception handler.
fn with_handler() -> String {
    GUEST.replacen(
        "call $leaf\n",
        "try_table (type $step) (catch_all 0) call $leaf end\n",
        1,
    )
}

fn config(copy_frames: bool) -> Config {
    let mut config = Config::new();
    config.compiler_inlining(Inlining::No);
    config.yurt_copy_frames(copy_frames);
    config
}

/// The engine that can copy frames, and one that runs the module as it is.
fn engines() -> [Engine; 2] {
    [true, false].map(|on| Engine::new(&config(on)).unwrap())
}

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

    config.native_unwind_info(false);
    refused(&config, "`native_unwind_info` cannot be disabled");
    config.native_unwind_info(true);

    config.guest_debug(true);
    refused(&config, "not supported with guest debugging");
    config.guest_debug(false);

    if cfg!(feature = "winch") {
        config.strategy(Strategy::Winch);
        refused(&config, "not supported with Winch");
        config.strategy(Strategy::Cranelift);
    }

    config.target("riscv64gc-unknown-linux-gnu").unwrap();
    refused(&config, "not supported on riscv64");
}

/// Where the guest keeps what it saves.
const DATA: i32 = 1024;

#[derive(Default)]
struct State {
    /// The instances that suspend together.
    guests: Vec<Instance>,
    /// How many calls of `pause` return before one suspends the guest.
    pauses: Option<u32>,
    rewinding: bool,
}

struct Guest {
    store: Store<State>,
}

/// The memories of a suspended guest.
struct Suspended(Vec<Vec<u8>>);

fn pause(mut caller: Caller<'_, State>, x: i32) -> Result<i32> {
    let guests = caller.data().guests.clone();
    let state = caller.data_mut();
    if state.rewinding {
        state.rewinding = false;
        for guest in guests {
            control(&mut caller, guest, "asyncify_stop_rewind", None)?;
        }
    } else if state.pauses == Some(0) {
        for guest in guests {
            control(&mut caller, guest, "asyncify_start_unwind", Some(DATA))?;
        }
    } else if let Some(pauses) = &mut state.pauses {
        *pauses -= 1;
    }
    Ok(x)
}

fn control(
    mut store: impl AsContextMut,
    guest: Instance,
    name: &str,
    data: Option<i32>,
) -> Result<()> {
    let function = guest.get_func(&mut store, name).unwrap();
    let data: Vec<_> = data.into_iter().map(Val::I32).collect();
    function.call(store, &data, &mut [])
}

impl Guest {
    /// The first of two instances calls `leaf` of the second as its `next`.
    fn new(module: &Module) -> Self {
        let mut store = Store::new(module.engine(), State::default());
        let pause = Func::wrap(&mut store, pause);
        let none = Func::wrap(&mut store, |_: i32| -> Result<i32> { bail!("no next") });
        let second = Instance::new(&mut store, module, &[pause.into(), none.into()]).unwrap();
        let next = second.get_func(&mut store, "leaf").unwrap();
        let first = Instance::new(&mut store, module, &[pause.into(), next.into()]).unwrap();
        let mut guest = Guest { store };
        for instance in [first, second] {
            guest.store.data_mut().guests.push(instance);
            let memory = guest.memory(instance);
            let area = [DATA + 8, DATA + 1024].map(i32::to_le_bytes).concat();
            memory
                .write(&mut guest.store, DATA as usize, &area)
                .unwrap();
        }
        guest
    }

    fn memory(&mut self, instance: Instance) -> Memory {
        instance.get_memory(&mut self.store, "memory").unwrap()
    }

    fn call(&mut self, name: &str, x: i32) -> Result<i32> {
        let guest = self.store.data().guests[0];
        let function = guest.get_typed_func::<i32, i32>(&mut self.store, name)?;
        function.call(&mut self.store, x)
    }

    /// Unwinds at the `pauses`th pause of a call, which must get that far.
    fn suspend(mut self, name: &str, x: i32, pauses: u32) -> Suspended {
        self.store.data_mut().pauses = Some(pauses);
        self.call(name, x).unwrap();
        assert_eq!(self.store.data().pauses, Some(0));
        let guests = self.store.data().guests.clone();
        let memories = guests.into_iter().map(|guest| {
            control(&mut self.store, guest, "asyncify_stop_unwind", None).unwrap();
            self.memory(guest).data(&self.store).to_vec()
        });
        Suspended(memories.collect())
    }

    /// Continues what another guest was doing.
    fn resume(&mut self, name: &str, suspended: &Suspended) -> Result<i32> {
        self.start_rewind(suspended);
        // Any argument will do: the function restores its own.
        let result = self.call(name, -1)?;
        assert!(!self.store.data().rewinding);
        // Every frame of the continuation was read.
        for guest in self.store.data().guests.clone() {
            let memory = self.memory(guest);
            let mut cursor = [0; 4];
            memory.read(&self.store, DATA as usize, &mut cursor)?;
            assert_eq!(i32::from_le_bytes(cursor), DATA + 8);
        }
        Ok(result)
    }

    fn start_rewind(&mut self, suspended: &Suspended) {
        let guests = self.store.data().guests.clone();
        for (guest, bytes) in guests.into_iter().zip(&suspended.0) {
            let memory = self.memory(guest);
            memory.write(&mut self.store, 0, bytes).unwrap();
            control(&mut self.store, guest, "asyncify_start_rewind", Some(DATA)).unwrap();
            let state = guest.get_typed_func::<(), i32>(&mut self.store, "asyncify_get_state");
            assert_eq!(state.unwrap().call(&mut self.store, ()).unwrap(), 2);
        }
        self.store.data_mut().rewinding = true;
    }
}

fn modules() -> [Module; 2] {
    modules_of(GUEST)
}

fn modules_of(wat: &str) -> [Module; 2] {
    engines().map(|engine| Module::new(&engine, wat).unwrap())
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
    let section = elf.section_by_name(ELF_WASMTIME_YURT_SUSPEND);
    let section = section.map(|section| section.data().unwrap().to_vec());
    (functions.collect(), section)
}

const ORDINARY: &str = r#"(module
    (import "host" "f" (func $f (param i32) (result i32)))
    (func (export "g") (param i32) (result i32)
        (i32.add (call $f (local.get 0)) (local.get 0))))"#;

/// The host takes them from any module.
#[test]
fn trampolines_to_the_host_save_what_a_call_preserves() {
    let engine = Engine::new(&config(true)).unwrap();
    let elf = engine.precompile_module(&wat::parse_str(ORDINARY).unwrap());
    let elf = elf.unwrap();
    let elf = object::File::parse(&*elf).unwrap();
    let section = elf.section_by_name(ELF_WASMTIME_YURT_SUSPEND).unwrap();
    let table = Table::parse(section.data().unwrap(), HOST.architecture).unwrap();
    let int = |number| Register::Int(number);
    let mut expected: Vec<_> = [3, 12, 13, 14, 15].map(int).to_vec();
    if cfg!(target_arch = "aarch64") {
        expected = (19..=28).map(int).collect();
        expected.extend((8..=15).map(Register::Float));
    }
    let mut trampolines = 0;
    for symbol in elf.symbols() {
        if !symbol
            .name()
            .unwrap()
            .ends_with("::wasm_to_array_trampoline")
        {
            continue;
        }
        trampolines += 1;
        let end = symbol.address() + symbol.size();
        let function = table.function(end as u32).unwrap().unwrap();
        for register in &expected {
            let mut saved = function.saved().iter();
            assert!(saved.any(|(saved, _)| saved == register), "{register:?}");
        }
        assert_eq!(function.saved().len(), expected.len());
    }
    assert!(trampolines > 0);
}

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
