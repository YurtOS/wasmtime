#![cfg(all(target_arch = "x86_64", feature = "host-arch", feature = "unwind"))]

use cranelift_codegen::cursor::{Cursor, FuncCursor};
use cranelift_codegen::ir::{self, InstBuilder, types::I64};
use cranelift_codegen::settings::{self, Configurable};
use cranelift_codegen::{CallValue, CallValues, Context, isa};

/// The text of a function with two calls and the answers to `requests`,
/// each a call, a tag and indices into the function's values:
/// 0 a parameter, 1 a constant, 2 a sum used by the first call, 3 a product
/// used only after the calls, 4 a sum nothing uses.
fn compile(opt_level: &str, requests: &[(usize, u32, &[usize])]) -> (Vec<u8>, Vec<CallValues>) {
    let mut flags = settings::builder();
    flags.set("opt_level", opt_level).unwrap();
    let isa = isa::lookup(target_lexicon::triple!("x86_64"))
        .unwrap()
        .finish(settings::Flags::new(flags))
        .unwrap();
    let mut f = ir::Function::new();
    f.signature.call_conv = isa::CallConv::Tail;
    f.signature.params.extend([ir::AbiParam::new(I64); 4]);
    f.signature.returns.push(ir::AbiParam::new(I64));
    let block = f.dfg.make_block();
    let dead = f.dfg.make_block();
    f.layout.append_block(block);
    f.layout.append_block(dead);
    let target = f.dfg.append_block_param(block, I64);
    let a = f.dfg.append_block_param(block, I64);
    let b = f.dfg.append_block_param(block, I64);
    let c = f.dfg.append_block_param(block, I64);
    let mut callee = ir::Signature::new(isa::CallConv::Tail);
    callee.params.push(ir::AbiParam::new(I64));
    let sig = f.import_signature(callee);
    let mut cursor = FuncCursor::new(&mut f);
    cursor.goto_bottom(block);
    let constant = cursor.ins().iconst(I64, 42);
    let sum = cursor.ins().iadd(a, b);
    let product = cursor.ins().imul(a, c);
    let unused = cursor.ins().iadd(b, c);
    let mut calls = vec![
        cursor.ins().call_indirect(sig, target, &[sum]),
        cursor.ins().call_indirect(sig, target, &[sum]),
    ];
    let result = cursor.ins().iadd(a, sum);
    let result = cursor.ins().iadd(result, product);
    let result = cursor.ins().iadd(result, constant);
    cursor.ins().return_(&[result]);
    // A call that no path reaches.
    cursor.goto_bottom(dead);
    calls.push(cursor.ins().call_indirect(sig, target, &[a]));
    cursor.ins().return_(&[a]);
    let values = [a, constant, sum, product, unused];
    for &(call, tag, indices) in requests {
        let values: Vec<_> = indices.iter().map(|&index| values[index]).collect();
        f.dfg.request_call_values(calls[call], tag, &values);
    }
    let mut ctx = Context::for_function(f);
    let code = ctx.compile(&*isa, &mut Default::default()).unwrap();
    let pcs: Vec<_> = code.buffer.call_sites().map(|c| c.ret_addr).collect();
    assert_eq!(pcs.len(), 2);
    let answers = code.buffer.call_values().to_vec();
    for answer in &answers {
        // Tags 10 and 11 are for the first and the second call.
        assert_eq!(answer.ret_addr, pcs[answer.tag as usize - 10]);
    }
    (code.code_buffer().to_vec(), answers)
}

#[test]
fn values_at_calls_are_located_without_changing_the_code() {
    for opt_level in ["none", "speed"] {
        let (baseline, none) = compile(opt_level, &[]);
        assert_eq!(none, []);
        let (text, answers) = compile(
            opt_level,
            &[(1, 11, &[]), (0, 10, &[0, 1, 2, 3, 0, 4]), (2, 12, &[0])],
        );
        assert_eq!(text, baseline, "{opt_level}");
        // The unreachable call has no answer, the empty request has one.
        assert_eq!(answers.len(), 2, "{opt_level}");
        assert_eq!((answers[1].tag, &answers[1].values[..]), (11, &[][..]));
        let values = &answers[0].values;
        assert_eq!(answers[0].tag, 10);
        // A value that lives across the call is in a stack slot or in a
        // register that the callee preserves.
        let place = |value| match value {
            CallValue::Register { .. } | CallValue::Frame(_) => value,
            other => panic!("{opt_level}: {other:?}"),
        };
        assert_eq!(place(values[0]), place(values[4]));
        assert_ne!(place(values[0]), place(values[2]));
        assert_eq!(values[1], CallValue::Const(42));
        if opt_level == "speed" {
            // The optimizer computes the product where it is used, after
            // the calls, and the unused sum nowhere.
            assert_eq!(values[3], CallValue::NotComputed);
            assert_eq!(values[5], CallValue::NotComputed);
        } else {
            // Computed before the call but used by nothing after it.
            assert_ne!(place(values[3]), place(values[0]));
            assert_eq!(values[5], CallValue::NotLive);
        }
    }
}

/// A function for `triple` that calls `first`, which returns a value
/// nothing uses, and then `second`, across which a parameter and a float
/// live. At the second call it asks for the parameter, a constant, the
/// float and the unused result.
fn two_calls(triple: &str, settings: &[(&str, &str)]) -> CallValues {
    use cranelift_codegen::ir::types::F64;
    let mut flags = settings::builder();
    for (name, value) in settings {
        flags.set(name, value).unwrap();
    }
    let isa = isa::lookup(triple.parse().unwrap())
        .unwrap()
        .finish(settings::Flags::new(flags))
        .unwrap();
    let conv = isa.default_call_conv();
    let mut f = ir::Function::new();
    f.signature.call_conv = conv;
    f.signature.params.extend([ir::AbiParam::new(I64); 2]);
    f.signature.params.push(ir::AbiParam::new(F64));
    f.signature.returns.push(ir::AbiParam::new(I64));
    f.signature.returns.push(ir::AbiParam::new(F64));
    let block = f.dfg.make_block();
    f.layout.append_block(block);
    let target = f.dfg.append_block_param(block, I64);
    let a = f.dfg.append_block_param(block, I64);
    let x = f.dfg.append_block_param(block, F64);
    let mut first = ir::Signature::new(conv);
    first.returns.push(ir::AbiParam::new(I64));
    let first = f.import_signature(first);
    let second = f.import_signature(ir::Signature::new(conv));
    let mut cursor = FuncCursor::new(&mut f);
    cursor.goto_bottom(block);
    let constant = cursor.ins().iconst(I64, 7);
    let call = cursor.ins().call_indirect(first, target, &[]);
    let unused = cursor.func.dfg.inst_results(call)[0];
    let call = cursor.ins().call_indirect(second, target, &[]);
    let sum = cursor.ins().iadd(a, constant);
    cursor.ins().return_(&[sum, x]);
    f.dfg
        .request_call_values(call, 5, &[a, constant, x, unused]);
    let mut ctx = Context::for_function(f);
    let code = ctx.compile(&*isa, &mut Default::default()).unwrap();
    let pcs: Vec<_> = code.buffer.call_sites().map(|c| c.ret_addr).collect();
    let [answer] = code.buffer.call_values() else {
        panic!("one answer");
    };
    assert_eq!((answer.tag, answer.ret_addr), (5, pcs[1]));
    answer.clone()
}

#[test]
fn a_result_nothing_uses_is_computed_but_not_live() {
    for opt_level in ["none", "speed"] {
        let values = two_calls("x86_64", &[("opt_level", opt_level)]).values;
        assert!(
            matches!(values[0], CallValue::Register { class: 0, .. }),
            "{opt_level}: {values:?}"
        );
        assert_eq!(values[1], CallValue::Const(7));
        // No register survives a System V call with a float in it.
        assert!(matches!(values[2], CallValue::Frame(offset) if offset < 0));
        // The first call ran and returned it; nothing holds it afterwards.
        assert_eq!(values[3], CallValue::NotLive, "{opt_level}");
    }
}

#[test]
fn the_single_pass_allocator_gives_no_locations() {
    let answer = two_calls("x86_64", &[("regalloc_algorithm", "single_pass")]);
    assert_eq!(
        answer.values,
        [
            CallValue::Allocator,
            CallValue::Const(7),
            CallValue::Allocator,
            CallValue::Allocator
        ]
    );
}

#[cfg(feature = "arm64")]
#[test]
fn a_target_that_is_not_verified_gives_no_locations() {
    let answer = two_calls("aarch64", &[]);
    assert_eq!(
        answer.values,
        [
            CallValue::Unverified,
            CallValue::Const(7),
            CallValue::Unverified,
            CallValue::Unverified
        ]
    );
}

/// A product is used after a call on each of two paths. The optimizer
/// computes it where it is used, so it is not computed at either call,
/// although by the second path it looks at the instruction for it sits
/// on the first.
#[test]
fn a_value_computed_on_another_path_is_not_computed() {
    let mut flags = settings::builder();
    flags.set("opt_level", "speed").unwrap();
    let isa = isa::lookup(target_lexicon::triple!("x86_64"))
        .unwrap()
        .finish(settings::Flags::new(flags))
        .unwrap();
    let mut f = ir::Function::new();
    f.signature.params.extend([ir::AbiParam::new(I64); 3]);
    f.signature.returns.push(ir::AbiParam::new(I64));
    let [entry, left, right] = core::array::from_fn(|_| f.dfg.make_block());
    for block in [entry, left, right] {
        f.layout.append_block(block);
    }
    let [target, a, b] = core::array::from_fn(|_| f.dfg.append_block_param(entry, I64));
    let plain = f.import_signature(ir::Signature::new(isa.default_call_conv()));
    let mut cursor = FuncCursor::new(&mut f);
    cursor.goto_bottom(entry);
    let product = cursor.ins().imul(a, b);
    cursor.ins().brif(a, left, &[], right, &[]);
    let mut calls = Vec::new();
    for block in [left, right] {
        cursor.goto_bottom(block);
        calls.push(cursor.ins().call_indirect(plain, target, &[]));
        cursor.ins().return_(&[product]);
    }
    for (tag, call) in calls.into_iter().enumerate() {
        f.dfg.request_call_values(call, tag as u32, &[product]);
    }
    let mut ctx = Context::for_function(f);
    let code = ctx.compile(&*isa, &mut Default::default()).unwrap();
    let answers = code.buffer.call_values();
    assert_eq!(answers.len(), 2);
    for answer in answers {
        assert_eq!(answer.values, [CallValue::NotComputed], "{}", answer.tag);
    }
}

/// A function of `(target, a, b)` built by `body`, which returns the call
/// to ask about and the values to ask for. Returns the answer.
fn one_call(
    opt_level: &str,
    params: &[ir::Type],
    body: impl FnOnce(&mut FuncCursor, ir::SigRef, &[ir::Value]) -> (ir::Inst, Vec<ir::Value>),
) -> Vec<CallValue> {
    let mut flags = settings::builder();
    flags.set("opt_level", opt_level).unwrap();
    let isa = isa::lookup(target_lexicon::triple!("x86_64"))
        .unwrap()
        .finish(settings::Flags::new(flags))
        .unwrap();
    let conv = isa.default_call_conv();
    let mut f = ir::Function::new();
    f.signature.call_conv = conv;
    f.signature.returns.push(ir::AbiParam::new(I64));
    let block = f.dfg.make_block();
    f.layout.append_block(block);
    let mut values = Vec::new();
    for &ty in params {
        f.signature.params.push(ir::AbiParam::new(ty));
        values.push(f.dfg.append_block_param(block, ty));
    }
    let mut callee = ir::Signature::new(conv);
    callee.params.push(ir::AbiParam::new(I64));
    let sig = f.import_signature(callee);
    let mut cursor = FuncCursor::new(&mut f);
    cursor.goto_bottom(block);
    let (call, asked) = body(&mut cursor, sig, &values);
    f.dfg.request_call_values(call, 1, &asked);
    let mut ctx = Context::for_function(f);
    let code = ctx.compile(&*isa, &mut Default::default()).unwrap();
    let [answer] = code.buffer.call_values() else {
        panic!("one answer");
    };
    answer.values.clone()
}

/// The sum is the call's argument and nothing uses it afterwards. A
/// register holds it up to the call, and the callee is free to change it.
#[test]
fn a_value_used_only_by_the_call_is_not_live() {
    for opt_level in ["none", "speed"] {
        let values = one_call(opt_level, &[I64; 3], |cursor, sig, v| {
            let sum = cursor.ins().iadd(v[1], v[2]);
            let call = cursor.ins().call_indirect(sig, v[0], &[sum]);
            cursor.ins().return_(&[v[1]]);
            (call, vec![sum, v[1]])
        });
        assert_eq!(values[0], CallValue::NotLive, "{opt_level}");
        assert!(
            matches!(values[1], CallValue::Register { .. } | CallValue::Frame(_)),
            "{opt_level}: {values:?}"
        );
    }
}

/// The optimizer replaces `a + 0` by `a`. The request follows: the sum is
/// where `a` is.
#[test]
fn a_request_follows_the_optimized_value() {
    let values = one_call("speed", &[I64; 2], |cursor, sig, v| {
        let zero = cursor.ins().iconst(I64, 0);
        let sum = cursor.ins().iadd(v[1], zero);
        let call = cursor.ins().call_indirect(sig, v[0], &[v[0]]);
        cursor.ins().return_(&[sum]);
        (call, vec![sum, v[1]])
    });
    assert!(
        matches!(values[1], CallValue::Register { .. } | CallValue::Frame(_)),
        "{values:?}"
    );
    assert_eq!(values[0], values[1]);
}

/// A 128-bit value is in two registers, which is not a place.
#[test]
fn a_value_in_two_registers_has_no_place() {
    use cranelift_codegen::ir::types::I128;
    let values = one_call("none", &[I64], |cursor, sig, v| {
        let wide = cursor.ins().uextend(I128, v[0]);
        let call = cursor.ins().call_indirect(sig, v[0], &[v[0]]);
        let low = cursor.ins().ireduce(I64, wide);
        cursor.ins().return_(&[low]);
        (call, vec![wide])
    });
    assert_eq!(values, [CallValue::NoRegister]);
}

/// The bits of a constant narrower than 64 bits are zero-extended.
#[test]
fn the_bits_of_a_constant_are_zero_extended() {
    use cranelift_codegen::ir::types::{I8, I32};
    for opt_level in ["none", "speed"] {
        let values = one_call(opt_level, &[I64], |cursor, sig, v| {
            let asked = vec![
                cursor.ins().iconst(I32, -1),
                cursor.ins().iconst(I32, i64::from(i32::MIN)),
                cursor.ins().iconst(I8, -2),
                cursor.ins().iconst(I64, -1),
                cursor.ins().f32const(-0.0),
                cursor.ins().f64const(-0.0),
            ];
            let call = cursor.ins().call_indirect(sig, v[0], &[v[0]]);
            cursor.ins().return_(&[v[0]]);
            (call, asked)
        });
        assert_eq!(
            values,
            [
                CallValue::Const(0xffff_ffff),
                CallValue::Const(0x8000_0000),
                CallValue::Const(0xfe),
                CallValue::Const(u64::MAX),
                CallValue::Const(0x8000_0000),
                CallValue::Const(1 << 63),
            ],
            "{opt_level}"
        );
    }
}

/// A range of a label as the register allocator reports it.
type DebugLocation = (
    u32,
    regalloc2::ProgPoint,
    regalloc2::ProgPoint,
    regalloc2::Allocation,
);

/// A function of `(target, a, b)` whose call sits in a second block that
/// takes `a` as a parameter from the only jump to it, and in which
/// `uadd_overflow(a, b)` leaves its flag unused. Each value is labelled for
/// the debugger with its index in the list asked for: `a`, the block
/// parameter, `b`, the flag, and the sum. Returns the text, the answer,
/// the debugger's ranges and the allocator's debug locations.
fn labelled(
    opt_level: &str,
    request: bool,
) -> (
    Vec<u8>,
    Vec<CallValues>,
    cranelift_codegen::ValueLabelsRanges,
    Vec<DebugLocation>,
) {
    use cranelift_codegen::ir::types::I32;
    let mut flags = settings::builder();
    flags.set("opt_level", opt_level).unwrap();
    let isa = isa::lookup(target_lexicon::triple!("x86_64"))
        .unwrap()
        .finish(settings::Flags::new(flags))
        .unwrap();
    let mut f = ir::Function::new();
    f.signature.call_conv = isa::CallConv::SystemV;
    for ty in [I64, I32, I32] {
        f.signature.params.push(ir::AbiParam::new(ty));
    }
    f.signature.returns.push(ir::AbiParam::new(I32));
    f.collect_debug_info();
    let entry = f.dfg.make_block();
    let block = f.dfg.make_block();
    f.layout.append_block(entry);
    f.layout.append_block(block);
    let target = f.dfg.append_block_param(entry, I64);
    let a = f.dfg.append_block_param(entry, I32);
    let b = f.dfg.append_block_param(entry, I32);
    let copy = f.dfg.append_block_param(block, I32);
    let sig = f.import_signature(ir::Signature::new(isa::CallConv::SystemV));
    let mut cursor = FuncCursor::new(&mut f);
    cursor.goto_bottom(entry);
    let (sum, overflow) = cursor.ins().uadd_overflow(a, b);
    cursor.ins().jump(block, &[a.into()]);
    cursor.goto_bottom(block);
    let call = cursor.ins().call_indirect(sig, target, &[]);
    let result = cursor.ins().iadd(copy, b);
    let result = cursor.ins().iadd(result, sum);
    cursor.ins().return_(&[result]);
    let values = [a, copy, b, overflow, sum];
    for (id, &value) in values.iter().enumerate() {
        f.dfg.values_labels.as_mut().unwrap().insert(
            value,
            ir::ValueLabelAssignments::Starts(vec![ir::ValueLabelStart {
                from: ir::RelSourceLoc::new(0),
                label: ir::ValueLabel::from_u32(id as u32),
            }]),
        );
    }
    if request {
        f.dfg.request_call_values(call, 3, &values);
    }
    let mut ctx = Context::for_function(f);
    let mut alloc = regalloc2::Ctx::default();
    let mut ctrl = Default::default();
    ctx.verify(&*isa).unwrap();
    ctx.optimize(&*isa, &mut ctrl).unwrap();
    let code = isa
        .compile_function(&ctx.func, &ctx.domtree, &mut alloc, false, &mut ctrl)
        .unwrap()
        .apply_params(&ctx.func.params);
    (
        code.code_buffer().to_vec(),
        code.buffer.call_values().to_vec(),
        code.value_labels_ranges.clone(),
        alloc.output.debug_locations.clone(),
    )
}

/// The allocator is asked about requested values with labels of its own.
/// They take numbers the function's labels do not use, and the debugger
/// never sees them: its ranges are the same with and without requests.
#[test]
fn requests_leave_debugger_ranges_unchanged() {
    for opt_level in ["none", "speed"] {
        let (text, none, ranges, _) = labelled(opt_level, false);
        assert_eq!(none, []);
        let (requested, answers, queried, _) = labelled(opt_level, true);
        assert_eq!(requested, text, "{opt_level}");
        assert_eq!(queried, ranges, "{opt_level}");
        assert!(ranges.keys().all(|label| label.as_u32() < 5), "{ranges:?}");
        let [answer] = &answers[..] else {
            panic!("{opt_level}: {answers:?}");
        };
        assert_eq!(answer.tag, 3);
        let place = |value: CallValue| match value {
            CallValue::Register { .. } | CallValue::Frame(_) => value,
            other => panic!("{opt_level}: {other:?}"),
        };
        place(answer.values[0]);
        place(answer.values[1]);
        place(answer.values[2]);
        place(answer.values[4]);
    }
}

/// Lowering redirects the unused overflow flag to no register at all. A
/// request for it says so, and asks the allocator nothing about it.
#[test]
fn an_unmaterialized_result_has_no_register() {
    for opt_level in ["none", "speed"] {
        let (_, answers, _, _) = labelled(opt_level, true);
        assert_eq!(answers[0].values[3], CallValue::NoRegister, "{opt_level}");
    }
}

/// A block parameter that only one jump passes is removed by the
/// optimizer, which makes it an alias of the value passed. The request
/// follows it there, and the allocator is asked about that register once.
#[test]
fn a_redundant_parameter_is_where_its_value_is() {
    let (_, answers, ranges, locations) = labelled("speed", true);
    let values = &answers[0].values;
    assert_eq!(values[1], values[0], "{values:?}");
    // Three registers are asked about, `a`, `b` and the sum, each under
    // one label the debugger does not see, and no range is reported twice.
    let mut private: Vec<_> = locations
        .iter()
        .map(|l| l.0)
        .filter(|&label| !ranges.contains_key(&ir::ValueLabel::from_u32(label)))
        .collect();
    private.sort_unstable();
    private.dedup();
    assert_eq!(private.len(), 3, "{locations:?}");
    let mut deduped = locations.clone();
    deduped.sort_unstable_by_key(|l| (l.0, l.1, l.2));
    deduped.dedup();
    assert_eq!(deduped.len(), locations.len(), "{locations:?}");
}

/// A `try_call` ends its block. It is answered as a plain call is.
#[test]
fn a_value_at_a_try_call_is_located() {
    let isa = isa::lookup(target_lexicon::triple!("x86_64"))
        .unwrap()
        .finish(settings::Flags::new(settings::builder()))
        .unwrap();
    let compile = |request: bool| {
        let mut f = ir::Function::new();
        f.signature.call_conv = isa::CallConv::Tail;
        f.signature.params.push(ir::AbiParam::new(I64));
        f.signature.returns.push(ir::AbiParam::new(I64));
        let entry = f.dfg.make_block();
        let resume = f.dfg.make_block();
        f.layout.append_block(entry);
        f.layout.append_block(resume);
        let live = f.dfg.append_block_param(entry, I64);
        let sig = f.import_signature(ir::Signature::new(isa::CallConv::Tail));
        let name = f.declare_imported_user_function(ir::UserExternalName::new(0, 0));
        let callee = f.import_function(ir::ExtFuncData {
            name: ir::ExternalName::User(name),
            signature: sig,
            colocated: false,
            patchable: false,
        });
        let normal = ir::BlockCall::new(resume, [], &mut f.dfg.value_lists);
        let table = f
            .dfg
            .exception_tables
            .push(ir::ExceptionTableData::new(sig, normal, []));
        let mut cursor = FuncCursor::new(&mut f);
        cursor.goto_bottom(entry);
        let constant = cursor.ins().iconst(I64, 9);
        let call = cursor.ins().try_call(callee, &[], table);
        cursor.goto_bottom(resume);
        let result = cursor.ins().iadd(live, constant);
        cursor.ins().return_(&[result]);
        if request {
            f.dfg.request_call_values(call, 4, &[live, constant]);
        }
        let mut ctx = Context::for_function(f);
        let code = ctx.compile(&*isa, &mut Default::default()).unwrap();
        let pcs: Vec<_> = code.buffer.call_sites().map(|c| c.ret_addr).collect();
        (
            code.code_buffer().to_vec(),
            pcs,
            code.buffer.call_values().to_vec(),
        )
    };
    let (text, pcs, none) = compile(false);
    assert_eq!(none, []);
    let (requested, _, answers) = compile(true);
    assert_eq!(requested, text);
    let [answer] = &answers[..] else {
        panic!("{answers:?}");
    };
    assert_eq!((answer.tag, answer.ret_addr), (4, pcs[0]));
    assert!(
        matches!(
            answer.values[..],
            [
                CallValue::Register { .. } | CallValue::Frame(_),
                CallValue::Const(9)
            ]
        ),
        "{answer:?}"
    );
}

/// A `stack_switch` is a call to Cranelift, but on x64 it is lowered to a
/// switch that adds no call site, so it has no return address and no
/// answer, not even the address of the call before it. A call after it is
/// answered at its own return address.
#[test]
fn a_stack_switch_has_no_answer() {
    let mut flags = settings::builder();
    flags.set("stack_switch_model", "basic").unwrap();
    let isa = isa::lookup(target_lexicon::triple!("x86_64"))
        .unwrap()
        .finish(settings::Flags::new(flags))
        .unwrap();
    let compile = |request: bool| {
        let conv = isa.default_call_conv();
        let mut f = ir::Function::new();
        f.signature.call_conv = conv;
        f.signature.params.extend([ir::AbiParam::new(I64); 3]);
        f.signature.returns.push(ir::AbiParam::new(I64));
        let block = f.dfg.make_block();
        f.layout.append_block(block);
        let v: Vec<_> = (0..3)
            .map(|_| f.dfg.append_block_param(block, I64))
            .collect();
        let mut callee = ir::Signature::new(conv);
        callee.params.push(ir::AbiParam::new(I64));
        let sig = f.import_signature(callee);
        let mut cursor = FuncCursor::new(&mut f);
        cursor.goto_bottom(block);
        let constant = cursor.ins().iconst(I64, 5);
        cursor.ins().call_indirect(sig, v[0], &[v[1]]);
        let payload = cursor.ins().stack_switch(v[0], v[1], v[2]);
        let switch = cursor.func.dfg.value_def(payload).unwrap_inst();
        let call = cursor.ins().call_indirect(sig, v[0], &[payload]);
        let result = cursor.ins().iadd(payload, constant);
        cursor.ins().return_(&[result]);
        if request {
            f.dfg.request_call_values(switch, 1, &[constant]);
            f.dfg.request_call_values(call, 2, &[constant]);
        }
        let mut ctx = Context::for_function(f);
        let code = ctx.compile(&*isa, &mut Default::default()).unwrap();
        let pcs: Vec<_> = code.buffer.call_sites().map(|c| c.ret_addr).collect();
        (
            code.code_buffer().to_vec(),
            pcs,
            code.buffer.call_values().to_vec(),
        )
    };
    let (text, pcs, none) = compile(false);
    assert_eq!(none, []);
    assert_eq!(pcs.len(), 2);
    let (requested, _, answers) = compile(true);
    assert_eq!(requested, text);
    let [answer] = &answers[..] else {
        panic!("{answers:?}");
    };
    assert_eq!(
        (answer.tag, answer.ret_addr, &answer.values[..]),
        (2, pcs[1], &[CallValue::Const(5)][..])
    );
}
