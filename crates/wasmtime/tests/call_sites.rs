//! `Engine::precompile_module_with_call_sites`: what it answers, and that
//! asking leaves the compiled module as it was.

#![cfg(all(
    feature = "cranelift",
    feature = "runtime",
    feature = "wat",
    target_arch = "x86_64"
))]

use std::collections::BTreeMap;
use wasmtime::call_sites::*;
use wasmtime::{Config, Engine, Inlining, Module, OptLevel, RegallocAlgorithm};

const WAT: &str = r#"
(module
  (import "h" "f" (func $imp (param i32)))
  (type $t (func))
  (table 1 funcref)
  (func $callee (param i32) (result i32) local.get 0)
  (func $a (param i32 i64) (result i32) (local f32 f64 i32 i32)
    (local.set 4 (i32.mul (local.get 0) (i32.const 3)))
    (drop (call $callee (i32.const 1)))
    (call $imp (i32.const 7))
    (if (local.get 0)
      (then (local.set 4 (i32.const 5)) (local.set 5 (i32.const 5)))
      (else (local.set 4 (i32.const 6)) (local.set 5 (i32.const 6))))
    (drop (call $callee (i32.const 2)))
    (drop (call $callee (i32.const 3)))
    (drop (call $callee (i32.const 4)))
    (i32.add
      (i32.add (local.get 0) (i64.eqz (local.get 1)))
      (local.get 4))
    return
    (drop (call $callee (i32.const 5))))
  (func $b (param i32)
    (call $imp (local.get 0))
    (call_indirect (type $t) (i32.const 0)))
  (func $c (param i32)
    (call_indirect (type $t) (i32.const 0))
    (call $imp (local.get 0))
    (call $imp (local.get 0)))
  (func $many (param i64 i64 i64 i64 i64 i64 i64) (result i64) local.get 6)
  (func $d (param i64) (result i64)
    (call $many (local.get 0) (local.get 0) (local.get 0) (local.get 0)
      (local.get 0) (local.get 0) (local.get 0))
    (i64.add (local.get 0))))
"#;

fn local(index: u32, ty: SavedType) -> SavedValue {
    SavedValue::Local { index, ty }
}

fn requests() -> CallSiteRequests {
    use SavedType::*;
    let a = BTreeMap::from([
        (
            0,
            vec![
                SavedValue::Const,
                local(0, I32),
                local(1, I64),
                local(4, I32),
                local(0, I32),
                local(2, F32),
                local(3, F64),
            ],
        ),
        (1, vec![SavedValue::Const, SavedValue::Const]),
        (2, vec![local(5, I32)]),
        (3, vec![local(0, I32), local(9, I32)]),
        (4, vec![local(1, I32)]),
        (5, vec![local(0, I32)]),
        (9, vec![]),
    ]);
    let b = BTreeMap::from([(0, vec![local(0, I32)]), (1, vec![])]);
    let c = BTreeMap::from([(1, vec![local(0, I32)])]);
    let d = BTreeMap::from([(0, vec![local(0, I64)])]);
    BTreeMap::from([
        (0, BTreeMap::from([(0, vec![])])),
        (2, a),
        (3, b),
        (4, c),
        (6, d),
        (99, BTreeMap::new()),
    ])
}

fn engine(configure: impl FnOnce(&mut Config)) -> Engine {
    let mut config = Config::new();
    configure(&mut config);
    Engine::new(&config).unwrap()
}

fn place_of(saved: &Saved) -> Result<Place, Missing> {
    match saved {
        Saved::Local { place, .. } => *place,
        Saved::Const => panic!("a constant has no place"),
    }
}

#[test]
fn answers() {
    let wasm = wat::parse_str(WAT).unwrap();
    let engine = engine(|c| {
        c.yurt_call_sites(true);
    });
    let (bytes, answers) = engine
        .precompile_module_with_call_sites(&wasm, requests())
        .unwrap();

    assert_eq!(
        answers.keys().copied().collect::<Vec<_>>(),
        [0, 2, 3, 4, 6, 99]
    );
    for imported_or_absent in [0, 99] {
        assert_eq!(
            answers[&imported_or_absent],
            FunctionCallSites {
                declined: Some(FunctionDeclined::NotCompiled),
                sites: BTreeMap::new(),
            }
        );
    }
    assert_eq!(
        answers[&3],
        FunctionCallSites {
            declined: Some(FunctionDeclined::IndirectCall),
            sites: BTreeMap::new(),
        }
    );

    let a = &answers[&2];
    assert_eq!(a.declined, None);
    assert_eq!(
        a.sites.keys().copied().collect::<Vec<_>>(),
        [0, 1, 2, 3, 4, 5, 9]
    );

    // Ordered values, duplicates kept, the type of each local.
    let first = a.sites[&0].values.as_ref().unwrap();
    assert_eq!(first.len(), 7);
    assert_eq!(first[0], Saved::Const);
    assert!(matches!(
        place_of(&first[1]),
        Ok(Place::Stack(_) | Place::Register(..))
    ));
    assert!(matches!(
        place_of(&first[2]),
        Ok(Place::Stack(_) | Place::Register(..))
    ));
    assert_ne!(place_of(&first[1]), place_of(&first[2]));
    // The product is overwritten on every path after the call, so the
    // optimizer never computes it.
    assert_eq!(place_of(&first[3]), Err(Missing::NotComputed));
    assert_eq!(first[4], first[1]);
    assert_eq!(
        first[5],
        Saved::Local {
            index: 2,
            ty: SavedType::F32,
            place: Ok(Place::Known(0)),
        }
    );
    assert_eq!(
        first[6],
        Saved::Local {
            index: 3,
            ty: SavedType::F64,
            place: Ok(Place::Known(0)),
        }
    );

    // Constants only, and a local that fails: the return address is there.
    assert_eq!(a.sites[&1].values, Ok(vec![Saved::Const, Saved::Const]));
    assert_eq!(
        a.sites[&2].values,
        Ok(vec![Saved::Local {
            index: 5,
            ty: SavedType::I32,
            place: Err(Missing::Join),
        }])
    );
    assert!(a.sites[&1].return_address.is_some());
    assert!(a.sites[&2].return_address.is_some());

    // A call whose values are refused is still a call with a return
    // address; one that is not translated has none.
    assert_eq!(a.sites[&3].values, Err(SiteDeclined::NoSuchLocal(9)));
    assert_eq!(a.sites[&4].values, Err(SiteDeclined::TypeMismatch(1)));
    for no_call in [5, 9] {
        assert_eq!(a.sites[&no_call].return_address, None);
    }
    assert_eq!(a.sites[&5].values, Err(SiteDeclined::Unreachable));
    assert_eq!(a.sites[&9].values, Err(SiteDeclined::NoSuchCall));

    // An indirect call that is not asked about does not decline the
    // function, and ordinals count it.
    let c = &answers[&4];
    assert_eq!(c.declined, None);
    assert!(matches!(
        place_of(&c.sites[&1].values.as_ref().unwrap()[0]),
        Ok(Place::Stack(_) | Place::Register(..))
    ));

    // Each return address follows a machine call in its function. The
    // calls of `$a` to `$callee` are direct, five bytes long, and in the
    // order of the body.
    let module = unsafe { Module::deserialize(&engine, &bytes).unwrap() };
    let text = module.text();
    let start = |index: u32| {
        let f = module
            .functions()
            .find(|f| f.index.as_u32() == index)
            .unwrap();
        (f.offset, f.len)
    };
    let (a_start, a_len) = start(2);
    let returns: Vec<usize> = (0..5)
        .map(|ordinal| a.sites[&ordinal].return_address.unwrap() as usize)
        .collect();
    assert!(returns.is_sorted_by(|a, b| a < b) && returns[4] < a_len);
    // `call rel32`, whose operand leads to `$callee`.
    let (callee, _) = start(1);
    for ordinal in [0, 2, 3, 4] {
        let ret = a_start + returns[ordinal];
        assert_eq!(text[ret - 5], 0xe8);
        let rel = i32::from_le_bytes(text[ret - 4..ret].try_into().unwrap());
        assert_eq!(ret as i64 + i64::from(rel), callee as i64);
    }
    // The import, asked about with constants only, is called through a
    // register: `call *%reg`, with a prefix for `r8` to `r15`.
    let ret = a_start + returns[1];
    assert_eq!(text[ret - 2], 0xff);
    assert_eq!(text[ret - 1] & 0xf8, 0xd0);
    let (c_start, c_len) = start(4);
    let ret = c.sites[&1].return_address.unwrap() as usize;
    assert!(ret < c_len);
    // `call *%reg`
    assert_eq!(text[c_start + ret - 2], 0xff);

    // The callee pops the arguments passed on the stack and the caller
    // then moves its stack pointer back, so this call does not end its
    // machine instruction. It is answered all the same.
    let d = &answers[&6].sites[&0];
    assert!(matches!(
        place_of(&d.values.as_ref().unwrap()[0]),
        Ok(Place::Stack(_) | Place::Register(..))
    ));
    let (d_start, d_len) = start(6);
    let ret = d.return_address.unwrap() as usize;
    assert!(ret < d_len);
    assert_eq!(text[d_start + ret - 5], 0xe8);
    // `sub $imm, %rsp`
    assert_eq!(text[d_start + ret..][..3], [0x48, 0x83, 0xec]);
}

#[test]
fn unoptimized_value_is_not_live() {
    let wasm = wat::parse_str(WAT).unwrap();
    let engine = engine(|c| {
        c.yurt_call_sites(true).cranelift_opt_level(OptLevel::None);
    });
    let (_, answers) = engine
        .precompile_module_with_call_sites(&wasm, requests())
        .unwrap();
    let first = answers[&2].sites[&0].values.as_ref().unwrap();
    assert_eq!(place_of(&first[3]), Err(Missing::NotLive));
}

#[test]
fn asking_changes_no_code() {
    let wasm = wat::parse_str(WAT).unwrap();
    for opt in [OptLevel::None, OptLevel::Speed] {
        let off = engine(|c| {
            c.cranelift_opt_level(opt);
        });
        let on = engine(|c| {
            c.cranelift_opt_level(opt).yurt_call_sites(true);
        });
        let plain = off.precompile_module(&wasm).unwrap();
        assert_eq!(on.precompile_module(&wasm).unwrap(), plain);
        let (asked, answers) = on
            .precompile_module_with_call_sites(&wasm, requests())
            .unwrap();
        assert!(answers[&2].sites[&0].return_address.is_some());
        assert_eq!(asked, plain);
    }
}

/// Every setting here compiles the same bytes whether or not it is asked.
/// Debug information is left out: two compilations with it already differ
/// without any request, so bytes cannot be compared.
#[test]
fn asking_changes_no_code_under_other_settings() {
    let wasm = wat::parse_str(WAT).unwrap();
    let mut settings: Vec<(&str, fn(&mut Config))> = vec![
        ("speed and size", |c| {
            c.cranelift_opt_level(OptLevel::SpeedAndSize);
        }),
        ("epochs", |c| {
            c.epoch_interruption(true);
        }),
        ("fuel", |c| {
            c.consume_fuel(true);
        }),
        ("single pass", |c| {
            c.cranelift_regalloc_algorithm(RegallocAlgorithm::SinglePass);
        }),
    ];
    #[cfg(feature = "parallel-compilation")]
    settings.push(("one thread", |c| {
        c.parallel_compilation(false);
    }));
    settings.push(("defaults", |_| {}));
    for (name, configure) in settings {
        let off = engine(configure);
        let on = engine(|c| {
            configure(c);
            c.yurt_call_sites(true);
        });
        let plain = off.precompile_module(&wasm).unwrap();
        let (asked, answers) = on
            .precompile_module_with_call_sites(&wasm, requests())
            .unwrap();
        assert!(answers[&2].sites[&0].return_address.is_some(), "{name}");
        assert_eq!(asked, plain, "{name}");
    }
}

const SHAPES: &str = r#"
(module
  (import "h" "f" (func $imp (param i32)))
  (func $callee (param i32) (result i32) local.get 0)
  (func $tail (param i32) (result i32)
    (if (local.get 0) (then (return_call $callee (i32.const 1))))
    (call $callee (local.get 0)))
  (func $folded (param i32)
    (if (i32.const 0) (then (call $imp (local.get 0))))
    (call $imp (local.get 0)))
  (func $types (param i32) (local v128 funcref EXTERNREF)
    (call $imp (local.get 0))
    (call $imp (local.get 0))
    (call $imp (local.get 0)))
  (func $known (param i32) (local i32 i32 i64 f32 f64)
    (local.set 1 (i32.const -1))
    (local.set 2 (i32.const 0x80000000))
    (local.set 3 (i64.const -1))
    (local.set 4 (f32.const -0))
    (local.set 5 (f64.const -0))
    (call $imp (local.get 0))))
"#;

#[test]
fn shapes() {
    use SavedType::*;
    // A local of type `externref` needs the collector to be built in.
    let externref = if cfg!(feature = "gc") {
        "externref"
    } else {
        "funcref"
    };
    let wasm = wat::parse_str(SHAPES.replace("EXTERNREF", externref)).unwrap();
    let engine = engine(|c| {
        c.yurt_call_sites(true);
    });
    let requests = BTreeMap::from([
        (2, BTreeMap::from([(0, vec![local(0, I32)]), (1, vec![])])),
        (3, BTreeMap::from([(0, vec![local(0, I32)]), (1, vec![])])),
        (
            4,
            BTreeMap::from([
                (0, vec![local(0, I32), local(1, I64)]),
                (1, vec![local(2, I32)]),
                (2, vec![local(3, I64)]),
            ]),
        ),
        (
            5,
            BTreeMap::from([(
                0,
                vec![
                    local(1, I32),
                    local(2, I32),
                    local(3, I64),
                    local(4, F32),
                    local(5, F64),
                ],
            )]),
        ),
    ]);
    let (bytes, answers) = engine
        .precompile_module_with_call_sites(&wasm, requests)
        .unwrap();
    let module = unsafe { Module::deserialize(&engine, &bytes).unwrap() };
    let text = module.text();
    let start = |index: u32| {
        let f = module
            .functions()
            .find(|f| f.index.as_u32() == index)
            .unwrap();
        f.offset
    };

    // A `return_call` is not counted: ordinal 0 is the `call`, a direct
    // call of `$callee` that returns here, and there is no ordinal 1.
    let tail = &answers[&2].sites;
    let ret = start(2) + tail[&0].return_address.unwrap() as usize;
    assert_eq!(text[ret - 5], 0xe8);
    let rel = i32::from_le_bytes(text[ret - 4..ret].try_into().unwrap());
    assert_eq!(ret as i64 + i64::from(rel), start(1) as i64);
    assert_eq!(tail[&1].values, Err(SiteDeclined::NoSuchCall));

    // The first call is translated and then removed with its branch.
    let folded = &answers[&3].sites;
    assert_eq!(folded[&0].values, Err(SiteDeclined::NotEmitted));
    assert_eq!(folded[&0].return_address, None);
    assert_eq!(folded[&1].values, Ok(vec![]));
    assert!(folded[&1].return_address.is_some());

    // A vector or a reference cannot be asked for, whatever type is named.
    let types = &answers[&4].sites;
    for (ordinal, index) in [(0, 1), (1, 2), (2, 3)] {
        assert_eq!(
            types[&ordinal].values,
            Err(SiteDeclined::UnsupportedType(index))
        );
        assert!(types[&ordinal].return_address.is_some());
    }

    // The bits of a known value are zero-extended to 64.
    let known: Vec<_> = answers[&5].sites[&0]
        .values
        .as_ref()
        .unwrap()
        .iter()
        .map(place_of)
        .collect();
    assert_eq!(
        known,
        [
            Ok(Place::Known(0xffff_ffff)),
            Ok(Place::Known(0x8000_0000)),
            Ok(Place::Known(u64::MAX)),
            Ok(Place::Known(0x8000_0000)),
            Ok(Place::Known(1 << 63)),
        ]
    );
}

#[test]
fn needs_the_setting() {
    let wasm = wat::parse_str(WAT).unwrap();
    let error = engine(|_| {})
        .precompile_module_with_call_sites(&wasm, requests())
        .unwrap_err();
    assert_eq!(
        error.to_string(),
        "`Config::yurt_call_sites` is not enabled"
    );
}

#[test]
fn inlining_declines_and_changes_no_code() {
    let wasm = wat::parse_str(WAT).unwrap();
    let off = engine(|c| {
        c.compiler_inlining(Inlining::Yes);
    });
    let on = engine(|c| {
        c.compiler_inlining(Inlining::Yes).yurt_call_sites(true);
    });
    let (asked, answers) = on
        .precompile_module_with_call_sites(&wasm, requests())
        .unwrap();
    assert_eq!(asked, off.precompile_module(&wasm).unwrap());
    for function in [2, 3, 4, 6] {
        assert_eq!(
            answers[&function],
            FunctionCallSites {
                declined: Some(FunctionDeclined::Inlining),
                sites: BTreeMap::new(),
            }
        );
    }
}

#[test]
fn the_single_pass_allocator_gives_no_locations() {
    let wasm = wat::parse_str(WAT).unwrap();
    let engine = engine(|c| {
        c.yurt_call_sites(true)
            .cranelift_regalloc_algorithm(RegallocAlgorithm::SinglePass);
    });
    let (_, answers) = engine
        .precompile_module_with_call_sites(&wasm, requests())
        .unwrap();
    let first = &answers[&2].sites[&0];
    assert!(first.return_address.is_some());
    let values = first.values.as_ref().unwrap();
    assert_eq!(values[0], Saved::Const);
    assert_eq!(place_of(&values[1]), Err(Missing::Allocator));
    assert_eq!(place_of(&values[2]), Err(Missing::Allocator));
    assert_eq!(place_of(&values[5]), Ok(Place::Known(0)));
}

#[cfg(feature = "winch")]
#[test]
fn turning_the_setting_off_leaves_winch_alone() {
    let mut config = Config::new();
    config
        .strategy(wasmtime::Strategy::Winch)
        .yurt_call_sites(false);
    Engine::new(&config).unwrap();
    // On, it is refused: the setting is Cranelift's.
    config.yurt_call_sites(true);
    assert!(Engine::new(&config).is_err());
}
