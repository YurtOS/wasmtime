//! `saved_registers` and `save_preserved_registers` for conventions and
//! targets that a test on the host cannot reach.

#![cfg(all(feature = "x86", feature = "arm64"))]

use cranelift_codegen::cursor::{Cursor, FuncCursor};
use cranelift_codegen::ir::{self, Function, InstBuilder};
use cranelift_codegen::isa::{self, CallConv};
use cranelift_codegen::settings::{self, Configurable};
use cranelift_codegen::{CompiledCode, Context};
use std::str::FromStr;

/// A function that calls a System V function.
fn compile(triple: &str, conv: CallConv, save_all: bool, unwind_info: bool) -> CompiledCode {
    let mut flags = settings::builder();
    flags.set("unwind_info", &unwind_info.to_string()).unwrap();
    let isa = isa::lookup(target_lexicon::Triple::from_str(triple).unwrap())
        .unwrap()
        .finish(settings::Flags::new(flags))
        .unwrap();
    let mut func = Function::new();
    func.signature = ir::Signature::new(conv);
    func.signature
        .params
        .push(ir::AbiParam::new(ir::types::I64));
    func.save_preserved_registers = save_all;
    let sig = func.import_signature(ir::Signature::new(CallConv::SystemV));
    let block = func.dfg.make_block();
    let callee = func.dfg.append_block_param(block, ir::types::I64);
    func.layout.append_block(block);
    let mut cursor = FuncCursor::new(&mut func);
    cursor.goto_bottom(block);
    cursor.ins().call_indirect(sig, callee, &[]);
    cursor.ins().return_(&[]);
    let mut ctx = Context::for_function(func);
    ctx.set_disasm(true);
    ctx.compile(&*isa, &mut Default::default()).unwrap();
    ctx.take_compiled_code().unwrap()
}

#[test]
fn answers_are_complete_or_missing() {
    for (triple, preserved) in [("x86_64", 5), ("aarch64", 18)] {
        let count = |conv, save_all, unwind_info| {
            let code = compile(triple, conv, save_all, unwind_info);
            code.buffer.saved_registers().map(|saved| saved.len())
        };
        assert_eq!(count(CallConv::Tail, true, true), Some(preserved));
        assert_eq!(count(CallConv::Tail, false, true), Some(0));
        assert_eq!(count(CallConv::Tail, true, false), None);
        // AArch64 saves whole vector registers here, which the unwind
        // information cannot say.
        let all = count(CallConv::PreserveAll, false, true);
        assert_eq!(all.is_some(), triple == "x86_64");
    }
}

/// The flag adds saves and removes none.
#[test]
fn save_preserved_registers_keeps_other_saves() {
    for (triple, register) in [("x86_64", "%r11"), ("aarch64", "x17")] {
        for save_all in [false, true] {
            let code = compile(triple, CallConv::PreserveAll, save_all, true);
            let text = code.vcode.unwrap();
            let prologue = text.split("block0").next().unwrap();
            assert!(
                prologue.contains(register),
                "{triple} {save_all}: {prologue}"
            );
        }
    }
}
