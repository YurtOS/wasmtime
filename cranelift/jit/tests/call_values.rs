//! Runs compiled code to check the answers to
//! `DataFlowGraph::request_call_values` against the machine: the callee is
//! a few instructions of assembly that copy the registers a callee
//! preserves and the caller's frame, and each reported location must hold
//! the value the test knows.

#![cfg(all(target_arch = "x86_64", target_os = "linux"))]

use cranelift_codegen::ir::types::{F64, I64};
use cranelift_codegen::ir::*;
use cranelift_codegen::isa::CallConv;
use cranelift_codegen::settings::{self, Configurable};
use cranelift_codegen::{CallValue, CallValues, Context};
use cranelift_frontend::*;
use cranelift_jit::*;
use cranelift_module::*;

// yurt_test_dump(buf): buf[0..6] = rbx, r12, r13, r14, r15, rbp as they
// are in its caller, then buf[6..70] = the 64 words below the caller's
// frame pointer, lowest address first.
core::arch::global_asm!(
    ".globl yurt_test_dump",
    "yurt_test_dump:",
    "mov [rdi], rbx",
    "mov [rdi + 8], r12",
    "mov [rdi + 16], r13",
    "mov [rdi + 24], r14",
    "mov [rdi + 32], r15",
    "mov [rdi + 40], rbp",
    "lea rsi, [rbp - 512]",
    "lea rdx, [rdi + 48]",
    "mov rcx, 64",
    "2:",
    "mov rax, [rsi]",
    "mov [rdx], rax",
    "add rsi, 8",
    "add rdx, 8",
    "dec rcx",
    "jnz 2b",
    "ret",
);

unsafe extern "C" {
    fn yurt_test_dump(buf: *mut u64);
}

const WORDS: usize = 70;

/// What `value` holds according to the dump.
fn read(dump: &[u64; WORDS], value: CallValue) -> u64 {
    match value {
        CallValue::Register { class: 0, hw_enc } => {
            let saved = [3, 12, 13, 14, 15];
            dump[saved.iter().position(|&r| r == hw_enc).unwrap()]
        }
        CallValue::Frame(offset) => {
            assert!((-512..0).contains(&offset) && offset % 8 == 0, "{offset}");
            dump[6 + ((offset + 512) / 8) as usize]
        }
        other => panic!("no location: {other:?}"),
    }
}

fn module() -> JITModule {
    let mut flags = settings::builder();
    // Unoptimized, so that each value is computed where it is written.
    flags.set("opt_level", "none").unwrap();
    flags.set("is_pic", "true").unwrap();
    flags.set("preserve_frame_pointers", "true").unwrap();
    flags.set("use_colocated_libcalls", "false").unwrap();
    let isa = cranelift_native::builder()
        .unwrap()
        .finish(settings::Flags::new(flags))
        .unwrap();
    let mut builder = JITBuilder::with_isa(isa, default_libcall_names());
    builder.symbol("yurt_test_dump", yurt_test_dump as *const u8);
    JITModule::new(builder)
}

fn dump_function(module: &mut JITModule) -> FuncId {
    let mut sig = Signature::new(CallConv::SystemV);
    sig.params.push(AbiParam::new(I64));
    module
        .declare_function("yurt_test_dump", Linkage::Import, &sig)
        .unwrap()
}

/// Defines `ctx.func` after `request` has asked for values, and returns
/// the one answer.
fn define(module: &mut JITModule, id: FuncId, ctx: &mut Context) -> CallValues {
    module.define_function(id, ctx).unwrap();
    let code = ctx.compiled_code().unwrap();
    let [answer] = code.buffer.call_values() else {
        panic!("one answer");
    };
    answer.clone()
}

#[test]
fn registers_and_slots_hold_the_values() {
    let mut module = module();
    let frontend = module.isa().frontend_config();
    let dump = dump_function(&mut module);
    let mut sig = Signature::new(CallConv::SystemV);
    sig.params
        .extend([AbiParam::new(I64), AbiParam::new(I64), AbiParam::new(F64)]);
    sig.returns.push(AbiParam::new(I64));
    let id = module
        .declare_function("caller", Linkage::Local, &sig)
        .unwrap();
    let mut ctx = Context::new();
    ctx.func = Function::with_name_signature(UserFuncName::user(0, id.as_u32()), sig);
    let mut func_ctx = FunctionBuilderContext::new();
    let mut b = FunctionBuilder::new(&mut ctx.func, &mut func_ctx);
    let block = b.create_block();
    b.append_block_params_for_function_params(block);
    b.switch_to_block(block);
    b.seal_block(block);
    let [buf, a, x] = core::array::from_fn(|i| b.block_params(block)[i]);
    // Ten integers live across the call, for five preserved registers.
    let mut values = vec![buf, a];
    for i in 1..=8 {
        values.push(b.ins().imul_imm_s(a, 2 * i + 1));
    }
    let y = b.ins().fadd(x, x);
    values.push(y);
    let dump = module.declare_func_in_func(dump, b.func);
    let call = b.ins().call(dump, &[buf]);
    let mut sum = b.ins().bitcast(I64, MemFlagsData::new(), y);
    for &value in &values[..10] {
        sum = b.ins().bxor(sum, value);
    }
    b.ins().return_(&[sum]);
    b.finalize(frontend);
    ctx.func.dfg.request_call_values(call, 1, &values);
    let answer = define(&mut module, id, &mut ctx);
    module.finalize_definitions().unwrap();

    let mut buf = [0u64; WORDS];
    let a = 0x0123_4567_89ab_cdefu64;
    let x = 1.25f64;
    let caller: extern "C" fn(*mut u64, u64, f64) -> u64 =
        unsafe { core::mem::transmute(module.get_finalized_function(id)) };
    let result = caller(buf.as_mut_ptr(), a, x);

    let mut expected = vec![buf.as_ptr() as u64, a];
    expected.extend((1..=8).map(|i| a.wrapping_mul(2 * i + 1)));
    expected.push((x + x).to_bits());
    assert_eq!(result, expected.iter().fold(0, |sum, value| sum ^ value));
    for (i, (&value, &expected)) in answer.values.iter().zip(&expected).enumerate() {
        assert_eq!(read(&buf, value), expected, "value {i} at {value:?}");
    }
    let registers = answer
        .values
        .iter()
        .filter(|v| matches!(v, CallValue::Register { .. }));
    let slots = answer
        .values
        .iter()
        .filter(|v| matches!(v, CallValue::Frame(_)));
    assert_eq!((registers.count(), slots.count()), (5, 6));
    // The float is in a slot: the callee preserves no float register.
    assert!(matches!(answer.values[10], CallValue::Frame(_)));
}

/// A function that tail-calls with more stack arguments than it received
/// moves its frame down to make room for them. The slot is still found
/// from the frame pointer.
#[test]
fn a_frame_moved_for_tail_call_arguments() {
    let mut module = module();
    let frontend = module.isa().frontend_config();
    let dump = dump_function(&mut module);

    let mut many = Signature::new(CallConv::Tail);
    many.params.extend([AbiParam::new(I64); 14]);
    many.returns.push(AbiParam::new(I64));
    let last = module
        .declare_function("last", Linkage::Local, &many)
        .unwrap();
    let mut ctx = Context::new();
    ctx.func = Function::with_name_signature(UserFuncName::user(0, last.as_u32()), many.clone());
    let mut func_ctx = FunctionBuilderContext::new();
    let mut b = FunctionBuilder::new(&mut ctx.func, &mut func_ctx);
    let block = b.create_block();
    b.append_block_params_for_function_params(block);
    b.switch_to_block(block);
    b.seal_block(block);
    let result = b.block_params(block)[13];
    b.ins().return_(&[result]);
    b.finalize(frontend);
    module.define_function(last, &mut ctx).unwrap();

    let mut sig = Signature::new(CallConv::Tail);
    sig.params.extend([AbiParam::new(I64), AbiParam::new(F64)]);
    sig.returns.push(AbiParam::new(I64));
    let middle = module
        .declare_function("middle", Linkage::Local, &sig)
        .unwrap();
    let mut ctx = Context::new();
    ctx.func = Function::with_name_signature(UserFuncName::user(0, middle.as_u32()), sig.clone());
    let mut b = FunctionBuilder::new(&mut ctx.func, &mut func_ctx);
    let block = b.create_block();
    b.append_block_params_for_function_params(block);
    b.switch_to_block(block);
    b.seal_block(block);
    let [buf, x] = core::array::from_fn(|i| b.block_params(block)[i]);
    let y = b.ins().fadd(x, x);
    let dump = module.declare_func_in_func(dump, b.func);
    let call = b.ins().call(dump, &[buf]);
    let bits = b.ins().bitcast(I64, MemFlagsData::new(), y);
    let mut args = vec![buf; 13];
    args.push(bits);
    let callee = module.declare_func_in_func(last, b.func);
    b.ins().return_call(callee, &args);
    b.finalize(frontend);
    ctx.func.dfg.request_call_values(call, 1, &[y, buf]);
    let answer = define(&mut module, middle, &mut ctx);

    let mut outer = Signature::new(CallConv::SystemV);
    outer
        .params
        .extend([AbiParam::new(I64), AbiParam::new(F64)]);
    outer.returns.push(AbiParam::new(I64));
    let entry = module
        .declare_function("entry", Linkage::Local, &outer)
        .unwrap();
    let mut ctx = Context::new();
    ctx.func = Function::with_name_signature(UserFuncName::user(0, entry.as_u32()), outer);
    let mut b = FunctionBuilder::new(&mut ctx.func, &mut func_ctx);
    let block = b.create_block();
    b.append_block_params_for_function_params(block);
    b.switch_to_block(block);
    b.seal_block(block);
    let [buf, x] = core::array::from_fn(|i| b.block_params(block)[i]);
    let callee = module.declare_func_in_func(middle, b.func);
    let call = b.ins().call(callee, &[buf, x]);
    let result = b.inst_results(call)[0];
    b.ins().return_(&[result]);
    b.finalize(frontend);
    module.define_function(entry, &mut ctx).unwrap();
    module.finalize_definitions().unwrap();

    let mut buf = [0u64; WORDS];
    let x = 2.5f64;
    let entry: extern "C" fn(*mut u64, f64) -> u64 =
        unsafe { core::mem::transmute(module.get_finalized_function(entry)) };
    assert_eq!(entry(buf.as_mut_ptr(), x), (x + x).to_bits());
    assert!(matches!(answer.values[0], CallValue::Frame(_)));
    assert_eq!(read(&buf, answer.values[0]), (x + x).to_bits());
    assert_eq!(read(&buf, answer.values[1]), buf.as_ptr() as u64);
}
