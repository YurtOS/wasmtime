//! Guests with random locals of every type that Asyncify saves, `v128`
//! included, instrumented as Binaryen does it: each value at the end of the
//! one before, aligned to 4.

use super::*;
use std::fmt::Write as _;
use std::ops::Range;

struct Random(u64);

impl Random {
    fn below(&mut self, n: u64) -> u64 {
        // xorshift64*
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        (self.0.wrapping_mul(0x2545_f491_4f6c_dd1d) >> 33) % n
    }

    fn pick<T: Copy>(&mut self, from: &[T]) -> T {
        from[self.below(from.len() as u64) as usize]
    }
}

/// Type, kind in the records, size.
type Kind = (&'static str, u8, usize);
const KINDS: [Kind; 5] = [
    ("i32", 0x7f, 4),
    ("i64", 0x7e, 8),
    ("f32", 0x7d, 4),
    ("f64", 0x7c, 8),
    ("v128", 0x7b, 16),
];
const V128: Kind = KINDS[4];

struct Local {
    kind: Kind,
    live: bool,
}

/// An expression of the parameter `$x`, not a constant for the most part.
fn value(random: &mut Random, ty: &str) -> String {
    let n = random.below(1 << 30);
    let x = format!("(i32.mul (local.get $x) (i32.const {}))", n | 1);
    let long = format!("(i64.mul (i64.extend_i32_s {x}) (i64.const 0x1_0001_{n:08x}))");
    match (ty, random.below(4)) {
        ("i32", 0) => format!("(i32.const {n})"),
        ("i32", _) => x,
        ("i64", _) => long,
        ("f32", _) => format!("(f32.convert_i32_s {x})"),
        ("f64", _) => format!("(f64.convert_i32_s {x})"),
        ("v128", 0) => format!("(v128.const i32x4 {n} 1 2 {})", n ^ 0x5555),
        ("v128", 1) => format!("(f32x4.convert_i32x4_s (i32x4.splat {x}))"),
        ("v128", 2) => format!("(v128.not (i32x4.replace_lane 1 (local.get $v) {x}))"),
        ("v128", _) => format!("(i64x2.replace_lane 1 (i64x2.splat {long}) (i64.const {n}))"),
        _ => unreachable!(),
    }
}

/// The 64 bits, or both halves of the 128, that make a value count.
fn bits(ty: &str, name: &str) -> Vec<String> {
    let get = format!("(local.get {name})");
    match ty {
        "i32" => vec![format!("(i64.extend_i32_u {get})")],
        "i64" => vec![get],
        "f32" => vec![format!("(i64.extend_i32_u (i32.reinterpret_f32 {get}))")],
        "f64" => vec![format!("(i64.reinterpret_f64 {get})")],
        _ => [0, 1]
            .map(|lane| format!("(i64x2.extract_lane {lane} {get})"))
            .to_vec(),
    }
}

struct Program {
    wasm: Vec<u8>,
    /// The bytes of the frames, innermost first, that nothing reads.
    dead: Vec<Range<usize>>,
    size: usize,
    vectors: usize,
}

/// `depth` functions that call each other. The last calls `pause`.
fn program(seed: u64, depth: usize) -> Program {
    let mut random = Random(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1);
    // Functions 0 and 1 are imports, 2 to 5 the controls, 6 is `leaf`.
    let mut functions = String::new();
    let mut records = Vec::new();
    let mut frames = Vec::new();
    let mut vectors = 0;
    for f in 0..depth {
        let mut locals = vec![
            Local {
                kind: KINDS[0],
                live: true,
            },
            Local {
                kind: V128,
                live: true,
            },
        ];
        for _ in 0..random.below(30) {
            locals.push(Local {
                kind: random.pick(&KINDS),
                live: random.below(4) != 0,
            });
        }
        vectors += locals.iter().filter(|local| local.kind == V128).count();
        let name = |i: usize| match i {
            0 => "$x".to_string(),
            1 => "$v".to_string(),
            _ => format!("$l{i}"),
        };

        // The locals are not saved in the order of their indices.
        let mut order: Vec<usize> = (0..locals.len()).collect();
        for i in (1..order.len()).rev() {
            order.swap(i, random.below(i as u64 + 1) as usize);
        }
        let mut writes = vec![0x41, 0];
        let (mut load, mut store) = (String::new(), String::new());
        let mut cursor = 4;
        let mut dead = Vec::new();
        for i in order {
            let Local {
                kind: (ty, kind, size),
                live,
            } = locals[i];
            let name = name(i);
            let at = format!("offset={cursor} align=4");
            writeln!(
                load,
                "(local.set {name} ({ty}.load {at} (local.get $cursor)))"
            )
            .unwrap();
            writeln!(
                store,
                "({ty}.store {at} (local.get $cursor) (local.get {name}))"
            )
            .unwrap();
            writes.push(if live { kind } else { kind & !0x40 });
            writes.extend(leb(i));
            if !live {
                dead.push(cursor..cursor + size);
            }
            cursor += size;
        }
        frames.push((cursor, dead));

        // Function, calls, recorded calls, ordinal, writes, cursor.
        records.extend(leb(6 + f));
        records.extend([1, 1, 0]);
        records.extend(leb(locals.len() + 1));
        records.extend(writes);
        records.extend(leb(cursor));

        let (mut declare, mut compute, mut count) = (String::new(), String::new(), String::new());
        for (i, local) in locals.iter().enumerate() {
            let name = name(i);
            let ty = local.kind.0;
            if i >= 2 {
                write!(declare, "(local {name} {ty})").unwrap();
                // Two locals can have one value.
                let same = (2..i).find(|j| locals[*j].kind == local.kind);
                let value = match same.filter(|_| random.below(5) == 0) {
                    Some(j) => format!("(local.get $l{j})"),
                    None => value(&mut random, ty),
                };
                writeln!(compute, "(local.set {name} {value})").unwrap();
            }
            for bits in bits(ty, &name).iter().filter(|_| local.live) {
                writeln!(
                    count,
                    "(local.set $h (i64.add (i64.mul (local.get $h) (i64.const 31)) {bits}))"
                )
                .unwrap();
            }
        }

        let argument = "(i32.add (local.get $x) (i32.const 1))";
        let vector = match locals.iter().rposition(|local| local.kind == V128) {
            Some(i @ 2..) => name(i),
            _ => name(1),
        };
        let arguments = format!("{argument} (local.get {vector})");
        let call = if f + 1 == depth {
            format!("(call $pause {argument})")
        } else if random.below(2) == 0 {
            format!("(call $f{} {arguments})", f + 1)
        } else {
            format!(
                "(call_indirect (type $step) {arguments} (i32.const {}))",
                f + 1
            )
        };
        let call = if random.below(3) == 0 {
            // A call with a handler preserves no register.
            format!(
                "(block $handler
                    (try_table (catch_all $handler)
                        (local.set $r {call}) (br $returned))
                    (unreachable))
                 (unreachable)"
            )
        } else {
            format!("(local.set $r {call})")
        };
        write!(
            functions,
            "(func $f{f} (type $step) (param $x i32) (param $v v128) (result i32)
                {declare} (local $cursor i32) (local $r i32) (local $h i64)
                (if (i32.eq (global.get $state) (i32.const 2)) (then
                    (i32.store (i32.const {DATA})
                        (i32.sub (i32.load (i32.const {DATA})) (i32.const {cursor})))
                    (local.set $cursor (i32.load (i32.const {DATA})))
                    {load}))
                (if (i32.eqz (global.get $state)) (then {compute}))
                (block $returned {call})
                (if (i32.eq (global.get $state) (i32.const 1)) (then
                    (local.set $cursor (i32.load (i32.const {DATA})))
                    (i32.store (local.get $cursor) (i32.const 0))
                    {store}
                    (i32.store (i32.const {DATA})
                        (i32.add (local.get $cursor) (i32.const {cursor})))
                    (return (i32.const 0))))
                (local.set $h (i64.extend_i32_u (local.get $r)))
                {count}
                (i32.wrap_i64 (i64.xor (local.get $h)
                    (i64.shr_u (local.get $h) (i64.const 32)))))"
        )
        .unwrap();
    }

    // The entry has a vector for its first callee, and saves its own.
    let entry = 6 + depth;
    records.extend(leb(entry));
    records.extend([1, 1, 0, 3, 0x41, 0, 0x7b, 1, 0x7f, 0, 24]);
    frames.push((24, Vec::new()));
    let table: String = (0..depth).map(|f| format!("$f{f} ")).collect();
    let wat = format!(
        r#"(module
            (type $step (func (param i32 v128) (result i32)))
            (import "host" "pause" (func $pause (param i32) (result i32)))
            (import "host" "next" (func $next (param i32) (result i32)))
            (memory (export "memory") 1)
            (controls)
            {functions}
            (table funcref (elem {table}))
            (func (export "leaf") (param $x i32) (result i32) (local $v v128) (local $c i32)
                (if (i32.eq (global.get $state) (i32.const 2)) (then
                    (i32.store (i32.const {DATA})
                        (i32.sub (i32.load (i32.const {DATA})) (i32.const 24)))
                    (local.set $c (i32.load (i32.const {DATA})))
                    (local.set $v (v128.load offset=4 align=4 (local.get $c)))
                    (local.set $x (i32.load offset=20 (local.get $c)))))
                (if (i32.eqz (global.get $state)) (then
                    (local.set $v (i8x16.splat (local.get $x)))))
                (local.set $x (i32.xor (local.get $x)
                    (call $f0 (local.get $x) (local.get $v))))
                (if (i32.eq (global.get $state) (i32.const 1)) (then
                    (local.set $c (i32.load (i32.const {DATA})))
                    (i32.store (local.get $c) (i32.const 0))
                    (v128.store offset=4 align=4 (local.get $c) (local.get $v))
                    (i32.store offset=20 (local.get $c) (local.get $x))
                    (i32.store (i32.const {DATA}) (i32.add (local.get $c) (i32.const 24)))))
                (i32.add (local.get $x) (i32x4.extract_lane 3 (local.get $v)))))"#
    );
    let mut all = leb(depth + 1);
    all.extend(records);

    let mut dead = Vec::new();
    let mut size = 0;
    // The innermost is the first to save.
    let (entry, inner) = frames.split_last().unwrap();
    for (len, ranges) in inner.iter().rev().chain([entry]) {
        dead.extend(ranges.iter().map(|r| size + r.start..size + r.end));
        size += len;
    }
    Program {
        wasm: with_records(&wat, 2, &[(0, all.len(), &all)]),
        dead,
        size,
        vectors,
    }
}

#[test]
fn vectors_are_copied() {
    copies_vectors(engines());
}

/// The kernel always has epoch checks on.
#[test]
fn vectors_with_epoch_checks_are_copied() {
    copies_vectors(
        [true, false]
            .map(|copy_frames| Engine::new(config(copy_frames).epoch_interruption(true)).unwrap()),
    );
}

/// A copy has the bytes of an unwind, and each form goes on from the copy.
fn copies_vectors(engines: [Engine; 2]) {
    let mut vectors = 0;
    let mut unaligned = 0;
    for seed in 0..150 {
        let program = program(seed, 1 + seed as usize % 4);
        vectors += program.vectors;
        let [module, stock] = [0, 1].map(|i| Module::new(&engines[i], &program.wasm).unwrap());
        let expected = Guest::new(&stock).call("leaf", 5).unwrap();
        assert_eq!(Guest::new(&module).call("leaf", 5).unwrap(), expected);

        let unwound = Guest::new(&stock).suspend("leaf", 5, 0);
        let mut frames = unwound.frames();
        assert_eq!(frames.len(), program.size);
        for range in &program.dead {
            unaligned += usize::from(range.len() == 16 && range.start % 16 != 0);
            frames[range.clone()].fill(0);
        }
        let mut guest = Guest::new(&module);
        let limit = guest.copy("leaf", 5, 0, program.size - 1);
        assert_eq!(limit, Err(CopyRefusal::TooLarge));
        let bytes = guest.copy("leaf", 5, 0, program.size).unwrap();
        assert_eq!(bytes, frames, "seed {seed}");
        assert_eq!(guest.call("leaf", 5).unwrap(), expected);

        let suspended = unwound.with_frames(&bytes);
        for module in [&module, &stock] {
            let result = Guest::new(module).resume("leaf", &suspended).unwrap();
            assert_eq!(result, expected, "seed {seed}");
        }
        // The frames of a stock form are copied too.
        let mut guest = Guest::new(&module);
        guest.start_rewind(&suspended);
        let again = guest.copy("leaf", -1, 0, usize::MAX).unwrap();
        assert_eq!(again, bytes, "seed {seed}");
    }
    assert!(vectors > 500 && unaligned > 50, "{vectors} {unaligned}");
}

/// The backend that does not run here compiles them too, and its section
/// passes the checks of whoever reads it. No call preserves a whole vector
/// register, so each vector is in the frame.
#[test]
fn both_backends_place_vectors() {
    for target in ["x86_64-unknown-linux-gnu", "aarch64-unknown-linux-gnu"] {
        let mut config = config(true);
        config.target(target).unwrap();
        let Ok(engine) = Engine::new(&config) else {
            // The build has the backend of its own machine only.
            assert!(!cfg!(feature = "all-arch") && !target.starts_with(std::env::consts::ARCH));
            continue;
        };
        let architecture = target
            .parse::<target_lexicon::Triple>()
            .unwrap()
            .architecture;
        let mut vectors = 0;
        for seed in 0..40 {
            let elf = engine.precompile_module(&program(seed, 4).wasm).unwrap();
            let elf = object::File::parse(&*elf).unwrap();
            let section = elf.section_by_name(ELF_WASMTIME_YURT_SUSPEND).unwrap();
            let table = Table::parse(section.data().unwrap(), architecture).unwrap();
            let text = elf.section_by_name(".text").unwrap().size();
            for address in 0..=text as u32 {
                let Some(function) = table.function(address).unwrap() else {
                    continue;
                };
                for value in function.call(address).unwrap().into_iter().flatten() {
                    let value = value.unwrap();
                    if value.ty == Type::V128 && value.place != Place::Constant(0) {
                        assert!(matches!(value.place, Place::Frame(_)), "{value:?}");
                        vectors += 1;
                    }
                }
            }
        }
        assert!(vectors > 500, "{vectors} on {target}");
    }
}
