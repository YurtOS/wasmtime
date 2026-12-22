//! Compiled callers mark values with `suspend_state`; the innermost callee
//! walks the frames and reads every value where the compiler says it is.

#![cfg(all(unix, any(target_arch = "x86_64", target_arch = "aarch64")))]

use cranelift_codegen::ir::{types::*, *};
use cranelift_codegen::isa::CallConv;
use cranelift_codegen::settings::{self, Configurable};
use cranelift_codegen::{
    Context, MachSuspendSite, RealReg, RegClass, SuspendOpKind, SuspendPlace, SuspendValue,
};
use cranelift_frontend::{FunctionBuilder, FunctionBuilderContext};
use cranelift_jit::{JITBuilder, JITModule};
use cranelift_module::{FuncId, Linkage, Module, default_libcall_names};
use std::collections::HashMap;

const OPT_LEVELS: [&str; 2] = ["none", "speed"];

struct Compiled {
    id: FuncId,
    start: usize,
    sites: Vec<MachSuspendSite>,
    saved: Vec<(RealReg, i32)>,
}

struct Jit {
    module: JITModule,
    functions: Vec<Compiled>,
}

type Regs = HashMap<(RegClass, u8), u64>;

impl Jit {
    fn new(opt_level: &str) -> Self {
        let mut flags = settings::builder();
        flags.set("opt_level", opt_level).unwrap();
        flags.set("preserve_frame_pointers", "true").unwrap();
        let isa = cranelift_native::builder()
            .unwrap()
            .finish(settings::Flags::new(flags))
            .unwrap();
        Self {
            module: JITModule::new(JITBuilder::with_isa(isa, default_libcall_names())),
            functions: Vec::new(),
        }
    }

    fn signature(&self, params: &[Type], returns: &[Type], call_conv: CallConv) -> Signature {
        let mut signature = Signature::new(call_conv);
        signature
            .params
            .extend(params.iter().map(|&ty| AbiParam::new(ty)));
        signature
            .returns
            .extend(returns.iter().map(|&ty| AbiParam::new(ty)));
        signature
    }

    fn define(&mut self, func: Function) -> FuncId {
        let name = format!("f{}", self.functions.len());
        let id = self
            .module
            .declare_function(&name, Linkage::Export, &func.signature)
            .unwrap();
        let mut ctx = Context::for_function(func);
        self.module.define_function(id, &mut ctx).unwrap();
        let buffer = &ctx.compiled_code().unwrap().buffer;
        self.functions.push(Compiled {
            id,
            start: 0,
            sites: buffer.suspend_sites().to_vec(),
            saved: buffer.saved_registers().unwrap(),
        });
        id
    }

    fn finish(&mut self) {
        self.module.finalize_definitions().unwrap();
        for f in &mut self.functions {
            f.start = self.module.get_finalized_function(f.id) as usize;
        }
    }

    /// `trampoline(a, b)` saves all preserved registers and calls
    /// `host(frame pointer, a, b)`, as the way out of a guest does.
    fn trampoline(&mut self, host: extern "C" fn(usize, usize, u64)) -> FuncId {
        let mut func = Function::with_name_signature(
            UserFuncName::default(),
            self.signature(&[I64, I64], &[], CallConv::Tail),
        );
        func.save_preserved_registers = true;
        let host_sig = self.signature(&[I64, I64, I64], &[], CallConv::SystemV);
        build(self, &mut func, |b, args| {
            let fp = b.ins().get_frame_pointer(I64);
            let callee = b.ins().iconst(I64, host as usize as i64);
            let sig = b.import_signature(host_sig);
            b.ins().call_indirect(sig, callee, &[fp, args[0], args[1]]);
            b.ins().return_(&[]);
        });
        self.define(func)
    }

    /// Reads the values of the `count` frames above the trampoline's,
    /// innermost first. `skew` takes each saved register from the place of
    /// the one that many further on.
    unsafe fn read(&self, trampoline_fp: usize, count: usize, skew: usize) -> Vec<Vec<[u8; 16]>> {
        let word = |addr: usize| unsafe { (addr as *const u64).read() };
        let load_saved = |regs: &mut Regs, f: &Compiled, fp: usize| {
            for (i, &(reg, _)) in f.saved.iter().enumerate() {
                let (_, offset) = f.saved[(i + skew) % f.saved.len()];
                let addr = fp.wrapping_add_signed(offset as isize);
                regs.insert((reg.class(), reg.hw_enc()), word(addr));
            }
        };
        let mut regs = Regs::new();
        let mut fp = trampoline_fp;
        let trampoline = self.functions.iter().find(|f| f.sites.is_empty()).unwrap();
        load_saved(&mut regs, trampoline, fp);
        let mut frames = Vec::new();
        for _ in 0..count {
            let ret = word(fp + 8) as usize;
            fp = word(fp) as usize;
            let (f, site) = self
                .functions
                .iter()
                .flat_map(|f| f.sites.iter().map(move |site| (f, site)))
                .find(|(f, site)| f.start + site.ret_addr as usize == ret)
                .expect("a site for the return address");
            let read = |value: &SuspendValue| {
                let mut bytes = [0; 16];
                let low = match value.place {
                    SuspendPlace::Constant(bits) => bits,
                    SuspendPlace::Int(reg) => regs[&(RegClass::Int, reg)],
                    SuspendPlace::Float(reg) => regs[&(RegClass::Float, reg)],
                    SuspendPlace::Frame(offset) => {
                        let addr = fp.wrapping_add_signed(offset as isize);
                        if value.ty.bits() == 128 {
                            bytes[8..].copy_from_slice(&word(addr + 8).to_le_bytes());
                        }
                        word(addr)
                    }
                };
                let low = if value.ty.bits() == 128 {
                    low
                } else {
                    value.evaluate(low)
                };
                bytes[..8].copy_from_slice(&low.to_le_bytes());
                bytes
            };
            frames.push(site.values.iter().map(read).collect());
            load_saved(&mut regs, f, fp);
        }
        frames
    }
}

fn build(jit: &Jit, func: &mut Function, body: impl FnOnce(&mut FunctionBuilder, &[Value])) {
    let mut ctx = FunctionBuilderContext::new();
    let mut b = FunctionBuilder::new(func, &mut ctx);
    let block = b.create_block();
    b.append_block_params_for_function_params(block);
    b.switch_to_block(block);
    let args = b.block_params(block).to_vec();
    body(&mut b, &args);
    b.seal_all_blocks();
    b.finalize(jit.module.target_config());
}

const TYPES: [Type; 7] = [I64, I32, F64, F32, I8X16, I16, I8];
/// Values per frame: more than there are callee-saved registers.
const VALUES: usize = 21;
const FRAMES: usize = 3;

/// The canaries, `FRAMES` times `VALUES`, distinct in every 8-byte word.
fn canaries() -> Vec<[u8; 16]> {
    let mut state = 0x9e37_79b9_7f4a_7c15_u64;
    let mut next = || {
        state = state.wrapping_mul(0xd134_2543_de82_ef95).wrapping_add(1);
        (state ^ (state >> 32)).to_le_bytes()
    };
    let mut canary = || {
        let mut bytes = [0; 16];
        bytes[..8].copy_from_slice(&next());
        bytes[8..].copy_from_slice(&next());
        bytes
    };
    (0..FRAMES * VALUES).map(|_| canary()).collect()
}

struct Walk {
    jit: Jit,
    canaries: Vec<[u8; 16]>,
    calls: usize,
    skewed_mismatches: usize,
}

impl Walk {
    fn mismatches(&self, frames: &[Vec<[u8; 16]>]) -> usize {
        // The innermost function is the last level.
        let expected = self.canaries.chunks(VALUES).rev();
        assert_eq!(frames.len(), FRAMES);
        let pairs = frames.iter().zip(expected);
        pairs
            .map(|(got, expected)| {
                assert_eq!(got.len(), VALUES);
                let is_wrong = |i: &usize| {
                    let len = TYPES[i % TYPES.len()].bytes() as usize;
                    got[*i][..len] != expected[*i][..len]
                };
                (0..VALUES).filter(is_wrong).count()
            })
            .sum()
    }
}

extern "C" fn check_walk(fp: usize, walk: usize, _: u64) {
    let walk = unsafe { &mut *(walk as *mut Walk) };
    let frames = unsafe { walk.jit.read(fp, FRAMES, 0) };
    assert_eq!(walk.mismatches(&frames), 0);
    // A saved register read from its neighbour's place must show.
    let frames = unsafe { walk.jit.read(fp, FRAMES, 1) };
    walk.skewed_mismatches = walk.mismatches(&frames);
    walk.calls += 1;
}

#[test]
fn values_are_where_the_answers_say() {
    for opt_level in OPT_LEVELS {
        let mut jit = Jit::new(opt_level);
        let mut callee = jit.trampoline(check_walk);
        // It takes more arguments than its callers, which grows their argument
        // areas, and moves their frames down.
        let signature = jit.signature(&[I64; 21], &[I64], CallConv::Tail);
        let mut func = Function::with_name_signature(UserFuncName::default(), signature);
        build(&jit, &mut func, |b, args| {
            b.ins().return_(&args[..1]);
        });
        let last = jit.define(func);
        // From the innermost out. Each loads its canaries, marks them, calls
        // the next, and uses some of them afterwards.
        for level in (0..FRAMES).rev() {
            let call_conv = [CallConv::SystemV, CallConv::Tail, CallConv::Tail][level];
            // The inner frames also take arguments on the stack.
            let params = [I64; 12];
            let params = if level == 0 { &params[..2] } else { &params };
            let signature = jit.signature(params, &[I64], call_conv);
            let mut func = Function::with_name_signature(UserFuncName::default(), signature);
            let func_ref = jit.module.declare_func_in_func(callee, &mut func);
            let last_ref = jit.module.declare_func_in_func(last, &mut func);
            build(&jit, &mut func, |b, args| {
                let offset = |i| i32::try_from((level * VALUES + i) * 16).unwrap();
                let values: Vec<Value> = (0..VALUES)
                    .map(|i| {
                        let ty = TYPES[i % TYPES.len()];
                        b.ins()
                            .load(ty, MemFlagsData::trusted(), args[1], offset(i))
                    })
                    .collect();
                b.ins().suspend_state(level as i64, &values);
                let sig = b.func.dfg.ext_funcs[func_ref].signature;
                let mut next_args = args.to_vec();
                next_args.resize(b.func.dfg.signatures[sig].params.len(), args[0]);
                let next_args = &next_args[..];
                let after = b.create_block();
                match level {
                    0 => {
                        b.ins().call(func_ref, next_args);
                        b.ins().jump(after, &[]);
                    }
                    1 => {
                        let addr = b.ins().func_addr(I64, func_ref);
                        b.ins().call_indirect(sig, addr, next_args);
                        b.ins().jump(after, &[]);
                    }
                    _ => {
                        let next = b.func.dfg.block_call(after, &[]);
                        let table = ExceptionTableData::new(sig, next, []);
                        let table = b.func.dfg.exception_tables.push(table);
                        b.ins().try_call(func_ref, next_args, table);
                    }
                }
                b.switch_to_block(after);
                let mut sum = values[0];
                for &value in values.iter().step_by(2 * TYPES.len()).skip(1) {
                    sum = b.ins().iadd(sum, value);
                }
                if level == 0 {
                    b.ins().return_(&[sum]);
                } else {
                    b.ins().return_call(last_ref, &[sum; 21]);
                }
            });
            callee = jit.define(func);
        }
        jit.finish();

        let places: Vec<SuspendPlace> = jit
            .functions
            .iter()
            .flat_map(|f| &f.sites)
            .flat_map(|site| site.values.iter().map(|value| value.place))
            .collect();
        let in_register = |p: &&SuspendPlace| matches!(p, SuspendPlace::Int(_));
        assert!(places.iter().filter(in_register).count() >= FRAMES);
        assert!(places.iter().any(|p| matches!(p, SuspendPlace::Frame(_))));

        let entry = jit.functions.last().unwrap().start;
        let entry: extern "C" fn(*mut Walk, *const [u8; 16]) -> i64 =
            unsafe { std::mem::transmute(entry) };
        let mut walk = Box::new(Walk {
            jit,
            canaries: canaries(),
            calls: 0,
            skewed_mismatches: 0,
        });
        let table = walk.canaries.as_ptr();
        let walk = &raw mut *walk;
        entry(walk, table);
        let walk = unsafe { &*walk };
        assert_eq!(walk.calls, 1);
        assert!(walk.skewed_mismatches > 0);
    }
}

struct Evaluation {
    jit: Jit,
    calls: usize,
}

extern "C" fn check_evaluation(fp: usize, evaluation: usize, expected: u64) {
    let evaluation = unsafe { &mut *(evaluation as *mut Evaluation) };
    let frames = unsafe { evaluation.jit.read(fp, 1, 0) };
    let got = u64::from_le_bytes(frames[0][0][..8].try_into().unwrap());
    assert_eq!(got, expected);
    evaluation.calls += 1;
}

/// The reader's arithmetic is the compiled code's, for each operation, type
/// and position of the constant.
#[test]
fn evaluation_matches_compiled_code() {
    use SuspendOpKind::*;
    let edge = [
        0_u64,
        1,
        7,
        33,
        0x7f,
        0x80,
        0x8000,
        1 << 31,
        1 << 63,
        u64::MAX,
        0x0123_4567_89ab_cdef,
    ];
    let ints = [I8, I16, I32, I64];
    // (operation, type of the operand, type of the result, constant, first)
    let mut cases = Vec::new();
    for from in ints {
        cases.extend([(Bnot, from, from, 0, false), (Ineg, from, from, 0, false)]);
        for to in ints {
            if to.bits() > from.bits() {
                cases.extend([(Uextend, from, to, 0, false), (Sextend, from, to, 0, false)]);
            } else if to.bits() < from.bits() {
                cases.push((Ireduce, from, to, 0, false));
            }
        }
        for kind in [Iadd, Isub, Imul, Band, Bor, Bxor, Ishl, Ushr, Sshr] {
            for constant in edge {
                for first in [false, true] {
                    cases.push((kind, from, from, constant, first));
                }
            }
        }
    }
    for opt_level in OPT_LEVELS {
        let mut jit = Jit::new(opt_level);
        let trampoline = jit.trampoline(check_evaluation);
        let mut seen = Vec::new();
        for &(kind, from, to, constant, first) in &cases {
            let signature = jit.signature(&[I64, I64], &[], CallConv::SystemV);
            let mut func = Function::with_name_signature(UserFuncName::default(), signature);
            let func_ref = jit.module.declare_func_in_func(trampoline, &mut func);
            build(&jit, &mut func, |b, args| {
                // A load, so that the operation is the only thing to follow.
                let x = b.ins().load(from, MemFlagsData::trusted(), args[1], 0);
                let (p, q) = if matches!(kind, Bnot | Ineg | Uextend | Sextend | Ireduce) {
                    (x, x)
                } else {
                    let shift = 64 - from.bits();
                    let c = ((constant << shift) as i64) >> shift;
                    let c = b.ins().iconst(from, c);
                    if first { (c, x) } else { (x, c) }
                };
                let value = match kind {
                    Uextend => b.ins().uextend(to, p),
                    Sextend => b.ins().sextend(to, p),
                    Ireduce => b.ins().ireduce(to, p),
                    Bnot => b.ins().bnot(p),
                    Ineg => b.ins().ineg(p),
                    Iadd => b.ins().iadd(p, q),
                    Isub => b.ins().isub(p, q),
                    Imul => b.ins().imul(p, q),
                    Band => b.ins().band(p, q),
                    Bor => b.ins().bor(p, q),
                    Bxor => b.ins().bxor(p, q),
                    Ishl => b.ins().ishl(p, q),
                    Ushr => b.ins().ushr(p, q),
                    Sshr => b.ins().sshr(p, q),
                };
                let actual = if to == I64 {
                    value
                } else {
                    b.ins().uextend(I64, value)
                };
                b.ins().suspend_state(0, &[value]);
                b.ins().call(func_ref, &[args[0], actual]);
                b.ins().return_(&[]);
            });
            jit.define(func);
            let ops = &jit.functions.last().unwrap().sites[0].values[0].ops;
            if opt_level == "none" {
                assert_eq!(ops.len(), 1);
                assert_eq!((ops[0].kind, ops[0].ty), (kind, to));
                assert_eq!(ops[0].constant_first, first && kind_has_constant(kind));
            }
            seen.push(ops.len());
        }
        assert!(seen.contains(&1));
        jit.finish();
        let entries: Vec<usize> = jit.functions[1..].iter().map(|f| f.start).collect();
        let mut evaluation = Box::new(Evaluation { jit, calls: 0 });
        let evaluation = &raw mut *evaluation;
        for &entry in &entries {
            let entry: extern "C" fn(*mut Evaluation, *const u64) =
                unsafe { std::mem::transmute(entry) };
            for leaf in &edge {
                entry(evaluation, leaf);
            }
        }
        let calls = unsafe { (*evaluation).calls };
        assert_eq!(calls, cases.len() * edge.len());
    }
}

fn kind_has_constant(kind: SuspendOpKind) -> bool {
    use SuspendOpKind::*;
    !matches!(kind, Bnot | Ineg | Uextend | Sextend | Ireduce)
}

/// Constants need no place, also when they are computed, and a chain longer
/// than the limit starts at a value on the way.
#[test]
fn constants_and_long_chains() {
    let mut jit = Jit::new("none");
    let trampoline = jit.trampoline(check_evaluation);
    let signature = jit.signature(&[I64, I64], &[], CallConv::SystemV);
    let mut func = Function::with_name_signature(UserFuncName::default(), signature);
    let func_ref = jit.module.declare_func_in_func(trampoline, &mut func);
    build(&jit, &mut func, |b, args| {
        let c = b.ins().iconst(I32, -3);
        let computed = b.ins().ishl_imm_u(c, 4);
        let computed = b.ins().iadd_imm_s(computed, 1);
        let float = b.ins().f32const(1.5);
        let mut chain = b.ins().load(I64, MemFlagsData::trusted(), args[1], 0);
        for i in 0..10 {
            chain = b.ins().imul_imm_s(chain, 3);
            chain = b.ins().iadd_imm_s(chain, i);
        }
        b.ins().suspend_state(7, &[chain, computed, float]);
        b.ins().call(func_ref, &[args[0], chain]);
        b.ins().return_(&[]);
    });
    jit.define(func);
    let site = &jit.functions[1].sites[0];
    assert_eq!(site.tag, 7);
    assert_eq!(site.values[0].ops.len(), 8);
    let constant = |i: usize| (site.values[i].place, site.values[i].ops.len());
    assert_eq!(constant(1), (SuspendPlace::Constant(0xffff_ffd1), 0));
    let bits = u64::from(1.5_f32.to_bits());
    assert_eq!(constant(2), (SuspendPlace::Constant(bits), 0));

    jit.finish();
    let entry = jit.functions[1].start;
    let entry: extern "C" fn(*mut Evaluation, *const u64) = unsafe { std::mem::transmute(entry) };
    let mut evaluation = Box::new(Evaluation { jit, calls: 0 });
    let evaluation = &raw mut *evaluation;
    entry(evaluation, &0x0123_4567_89ab_cdef);
    assert_eq!(unsafe { (*evaluation).calls }, 1);
}

/// A marker whose call is unreachable has no answer, and saved registers are
/// reported only with the unwind information they are read from.
#[test]
fn missing_answers() {
    for (unwind_info, saved) in [("true", true), ("false", false)] {
        let mut flags = settings::builder();
        flags.set("unwind_info", unwind_info).unwrap();
        let isa = cranelift_native::builder()
            .unwrap()
            .finish(settings::Flags::new(flags))
            .unwrap();
        let jit = Jit::new("none");
        let signature = jit.signature(&[I64], &[], CallConv::SystemV);
        let mut func = Function::with_name_signature(UserFuncName::default(), signature);
        let sig = func.import_signature(jit.signature(&[], &[], CallConv::SystemV));
        build(&jit, &mut func, |b, args| {
            b.ins().suspend_state(1, args);
            b.ins().call_indirect(sig, args[0], &[]);
            b.ins().return_(&[]);
            let dead = b.create_block();
            b.switch_to_block(dead);
            b.ins().suspend_state(2, args);
            b.ins().call_indirect(sig, args[0], &[]);
            b.ins().return_(&[]);
        });
        let mut ctx = Context::for_function(func);
        let code = ctx.compile(&*isa, &mut Default::default()).unwrap();
        let tags: Vec<i64> = code.buffer.suspend_sites().iter().map(|s| s.tag).collect();
        assert_eq!(tags, [1]);
        assert_eq!(code.buffer.saved_registers().is_some(), saved);
    }
}
