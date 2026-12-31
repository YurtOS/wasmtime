//! The two forms of a function of an Asyncified module: see
//! `Tunables::yurt_copy_frames`.
//!
//! In the fast form Asyncify's state is always 0. The stock form is compiled
//! as the module has it, and runs the fast form of what it calls while the
//! state is 0. In both, each call at which the guest can be suspended keeps
//! what it would save readable.

use crate::alias_region::AliasRegions;
use crate::compiler::Compiler;
use crate::{BuiltinFunctionSignatures, TRAP_INTERNAL_ASSERT};
use cranelift_codegen::ir::{self, InstBuilder, MemFlagsData, types};
use cranelift_codegen::isa::TargetIsa;
use cranelift_codegen::{MachBufferFinalized, RegClass, SuspendOpKind, SuspendPlace, SuspendValue};
use cranelift_frontend::{FunctionBuilder, Variable};
use std::collections::{HashMap, hash_map};
use std::sync::Arc;
use target_lexicon::Architecture;
use wasmtime_environ::prelude::*;
use wasmtime_environ::yurt_suspend::{
    self as suspend, Budget, FunctionBuilder as Metadata, Op, OpKind, Place, Register, Type,
};
use wasmtime_environ::{
    BuiltinFunctionIndex, FuncIndex, FuncKey, GetPtrSize, GlobalIndex, ModuleTranslation,
    RecordedCall, RecordedType, RecordedWrite, VMOffsets,
};

/// The recorded calls of a function and which values are kept for each.
#[derive(Default)]
pub(crate) struct Calls {
    recorded: Arc<[RecordedCall]>,
    budget: Budget,
    /// The tag of a `suspend_state` is an index into both.
    kept: Vec<Kept>,
}

/// The locals that a call keeps, each once: its type, and the index of its
/// value among those of the `suspend_state`.
#[derive(Default)]
struct Kept {
    types: Vec<Type>,
    indices: HashMap<u32, usize>,
}

/// The form of a function that is being translated.
pub(crate) struct Form {
    state: GlobalIndex,
    stock: bool,
    calls: Calls,
    /// How many calls came before, those without a record included.
    ordinal: u32,
    /// The `suspend_state` of the current call.
    marker: Option<(i64, Vec<ir::Value>)>,
}

impl Form {
    /// `None` for a function that has one form, the one in the module.
    pub(crate) fn new(translation: &ModuleTranslation<'_>, key: FuncKey) -> Option<Self> {
        let records = translation.yurt_records.as_ref()?;
        let (_, function) = key.wasm_function()?;
        let function = translation.module.func_index(function);
        if records.controls.contains(&function) {
            return None;
        }
        Some(Form {
            state: records.state,
            stock: matches!(key, FuncKey::YurtStockFunction(..)),
            calls: Calls {
                recorded: records.calls(function).cloned().unwrap_or_default(),
                budget: translation.yurt_values.clone(),
                kept: Vec::new(),
            },
            ordinal: 0,
            marker: None,
        })
    }

    /// The state, if this is the stock form.
    pub(crate) fn stock_state(&self) -> Option<GlobalIndex> {
        self.stock.then_some(self.state)
    }

    /// Whether this global is 0 in this form.
    pub(crate) fn is_zero(&self, global: GlobalIndex) -> bool {
        !self.stock && global == self.state
    }

    /// Comes before the translation of each `call` and `call_indirect`, those
    /// in unreachable code included.
    pub(crate) fn begin_call(&mut self, builder: &mut FunctionBuilder<'_>, reachable: bool) {
        self.marker = None;
        let ordinal = self.ordinal;
        self.ordinal += 1;
        let next = self.calls.recorded.get(self.calls.kept.len());
        let Some(call) = next.filter(|call| call.ordinal == ordinal) else {
            return;
        };

        let mut kept = Kept::default();
        if reachable {
            let mut values = Vec::new();
            for write in &call.writes {
                if let RecordedWrite::Local {
                    index,
                    ty,
                    live: true,
                } = *write
                    && let hash_map::Entry::Vacant(entry) = kept.indices.entry(index)
                {
                    entry.insert(values.len());
                    kept.types.push(value_type(ty));
                    values.push(builder.use_var(Variable::from_u32(index)));
                }
            }
            self.marker = Some((self.calls.kept.len() as i64, values));
        }
        self.calls.kept.push(kept);
    }

    /// Comes directly before each instruction that makes the current call.
    pub(crate) fn mark(&self, builder: &mut FunctionBuilder<'_>) {
        if let Some((tag, values)) = &self.marker {
            builder.ins().suspend_state(*tag, values);
        }
    }

    /// `None` for a function without a recorded call.
    pub(crate) fn finish(self) -> Option<Calls> {
        let Calls { recorded, kept, .. } = &self.calls;
        assert_eq!(kept.len(), recorded.len(), "a recorded call is missing");
        (!recorded.is_empty()).then_some(self.calls)
    }
}

/// How a trampoline calls a Wasm function.
pub(crate) struct Entry {
    /// The block to do it in.
    pub(crate) block: ir::Block,
    pub(crate) callee: FuncKey,
    pub(crate) signature: ir::Signature,
    pub(crate) args: Vec<ir::Value>,
    /// The block that takes the results.
    pub(crate) normal_return: ir::Block,
}

/// What a trampoline from the host knows of a function whose form depends on
/// Asyncify's state.
pub(crate) struct EntryState {
    state_offset: i32,
    stock: Option<FuncKey>,
}

impl EntryState {
    /// `None` for a function that the host can call in every state.
    pub(crate) fn new(
        isa: &dyn TargetIsa,
        translation: &ModuleTranslation<'_>,
        function: FuncIndex,
    ) -> Option<Self> {
        let records = translation.yurt_records.as_ref()?;
        if records.controls.contains(&function) {
            return None;
        }
        let module = &translation.module;
        let state = module.defined_global_index(records.state).unwrap();
        let offsets = VMOffsets::new(isa.pointer_bytes(), module);
        let key = FuncKey::YurtStockFunction(
            translation.module_index(),
            module.defined_func_index(function).unwrap(),
        );
        Some(EntryState {
            state_offset: i32::try_from(offsets.globals().at(state)).unwrap(),
            stock: translation.has_yurt_stock_form(function).then_some(key),
        })
    }

    /// Splits `entry` in two: itself in state 0, and in every other state the
    /// stock form of its function, or a trap if it has none.
    pub(crate) fn entries<O: GetPtrSize>(
        self,
        compiler: &Compiler,
        builder: &mut FunctionBuilder<'_>,
        alias_regions: &mut AliasRegions<O>,
        entry: Entry,
    ) -> Vec<Entry> {
        let vmctx = entry.args[0];
        let region = alias_regions.public_global_region(builder.func);
        let flags = MemFlagsData::trusted().with_alias_region(Some(region));
        let state = builder
            .ins()
            .load(types::I32, flags, vmctx, self.state_offset);
        let pointer = compiler.isa().pointer_type();
        let null = builder.ins().iconst(pointer, 0);
        let normal = builder.create_block();
        let rewinding = builder.create_block();
        builder.set_cold_block(rewinding);
        builder.ins().brif(state, rewinding, &[], normal, &[]);

        let other = match self.stock {
            Some(callee) => Entry {
                block: rewinding,
                callee,
                signature: entry.signature.clone(),
                args: entry.args.clone(),
                normal_return: entry.normal_return,
            },
            None => {
                // The runtime has no form for a null pointer, so this traps.
                let builtin = BuiltinFunctionIndex::yurt_stock_form();
                let returned = builder.create_block();
                builder.append_block_param(returned, pointer);
                builder.switch_to_block(returned);
                builder.ins().trap(TRAP_INTERNAL_ASSERT);

                Entry {
                    block: rewinding,
                    callee: FuncKey::WasmToBuiltinTrampoline(builtin),
                    signature: BuiltinFunctionSignatures::new(compiler).wasm_signature(builtin),
                    args: vec![vmctx, null],
                    normal_return: returned,
                }
            }
        };
        let entry = Entry {
            block: normal,
            ..entry
        };
        vec![entry, other]
    }
}

/// The registers of its callers that a compiled function saves, and where.
fn saved(code: &MachBufferFinalized) -> Result<Vec<(Register, i32)>> {
    let saved = code
        .saved_registers()
        .ok_or_else(|| format_err!("the unwind information lacks a saved register"))?;
    let saved = saved.into_iter().map(|(register, offset)| {
        let number = register.hw_enc();
        let register = match register.class() {
            RegClass::Int => Register::Int(number),
            _ => Register::Float(number),
        };
        (register, offset)
    });
    Ok(saved.collect())
}

/// Checks that a trampoline to a host function saves the registers where the
/// runtime looks for them.
pub(crate) fn check_trampoline(code: &MachBufferFinalized, target: Architecture) -> Result<()> {
    let mut saved = saved(code)?;
    saved.sort_by_key(|(_, offset)| *offset);
    ensure!(
        saved == suspend::trampoline_saves(target),
        "a trampoline saves its registers at {saved:?}"
    );
    Ok(())
}

/// The metadata of a compiled function with these recorded calls.
pub(crate) fn metadata(
    code: &MachBufferFinalized,
    target: Architecture,
    calls: &Calls,
) -> Result<Metadata> {
    let frame = code.frame_layout().expect("every function has a layout");
    let mut metadata = Metadata::new(
        target,
        code.total_size(),
        frame.frame_to_fp_offset,
        saved(code)?,
        calls.budget.clone(),
    )?;
    for site in code.suspend_sites() {
        metadata.call(site.ret_addr)?;
        let call = &calls.recorded[site.tag as usize];
        let kept = &calls.kept[site.tag as usize];
        let values = kept.types.iter().zip(&site.values);
        let values: Vec<_> = values.map(|(ty, value)| location(*ty, value)).collect();
        for write in &call.writes {
            match write {
                RecordedWrite::Constant(bits) => {
                    metadata.value(&constant(Type::I32, (*bits).into()))?
                }
                RecordedWrite::Local {
                    ty, live: false, ..
                } => metadata.value(&constant(value_type(*ty), 0))?,
                RecordedWrite::Local { index, .. } => {
                    metadata.value(&values[kept.indices[index]])?
                }
            }
        }
    }
    Ok(metadata)
}

fn constant(ty: Type, bits: u64) -> suspend::Value {
    suspend::Value {
        ty,
        place: Place::Constant(bits),
        place_ty: ty,
        ops: Vec::new(),
    }
}

fn location(ty: Type, value: &SuspendValue) -> suspend::Value {
    let ops = value.ops.iter().map(|op| Op {
        kind: match op.kind {
            SuspendOpKind::Uextend => OpKind::Uextend,
            SuspendOpKind::Sextend => OpKind::Sextend,
            SuspendOpKind::Ireduce => OpKind::Ireduce,
            SuspendOpKind::Bnot => OpKind::Bnot,
            SuspendOpKind::Ineg => OpKind::Ineg,
            SuspendOpKind::Iadd => OpKind::Iadd,
            SuspendOpKind::Isub => OpKind::Isub,
            SuspendOpKind::Imul => OpKind::Imul,
            SuspendOpKind::Band => OpKind::Band,
            SuspendOpKind::Bor => OpKind::Bor,
            SuspendOpKind::Bxor => OpKind::Bxor,
            SuspendOpKind::Ishl => OpKind::Ishl,
            SuspendOpKind::Ushr => OpKind::Ushr,
            SuspendOpKind::Sshr => OpKind::Sshr,
        },
        ty: place_type(op.ty),
        constant: op.constant,
        constant_first: op.constant_first,
    });
    suspend::Value {
        ty,
        place: match value.place {
            SuspendPlace::Constant(bits) => Place::Constant(bits),
            SuspendPlace::Int(number) => Place::Register(Register::Int(number)),
            SuspendPlace::Float(number) => Place::Register(Register::Float(number)),
            SuspendPlace::Frame(offset) => Place::Frame(offset),
        },
        place_ty: place_type(value.ty),
        ops: ops.collect(),
    }
}

fn value_type(ty: RecordedType) -> Type {
    match ty {
        RecordedType::I32 => Type::I32,
        RecordedType::I64 => Type::I64,
        RecordedType::F32 => Type::F32,
        RecordedType::F64 => Type::F64,
        RecordedType::V128 => Type::V128,
    }
}

fn place_type(ty: ir::Type) -> Type {
    match ty {
        types::I8 => Type::I8,
        types::I16 => Type::I16,
        types::I32 => Type::I32,
        types::I64 => Type::I64,
        types::F32 => Type::F32,
        types::F64 => Type::F64,
        ty if ty.is_vector() && ty.bits() == 128 => Type::V128,
        _ => unreachable!("no recorded local is computed from {ty}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use cranelift_codegen::SuspendOp;

    /// The runtime does the operations as Cranelift does.
    #[test]
    fn evaluation_agrees() {
        use SuspendOpKind::*;
        let edge = [
            0,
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
        let ints = [types::I8, types::I16, types::I32, types::I64];
        let mut ops = Vec::new();
        for from in ints {
            let mut push = |kind, ty, constant, constant_first| {
                let op = SuspendOp {
                    kind,
                    ty,
                    constant,
                    constant_first,
                };
                ops.push((from, op));
            };
            push(Bnot, from, 0, false);
            push(Ineg, from, 0, false);
            for to in ints {
                if to.bits() > from.bits() {
                    push(Uextend, to, 0, false);
                    push(Sextend, to, 0, false);
                } else if to.bits() < from.bits() {
                    push(Ireduce, to, 0, false);
                }
            }
            for kind in [Iadd, Isub, Imul, Band, Bor, Bxor, Ishl, Ushr, Sshr] {
                for constant in edge {
                    push(kind, from, constant, false);
                    push(kind, from, constant, true);
                }
            }
        }
        let places = |ty| SuspendValue {
            place: SuspendPlace::Int(0),
            ty,
            ops: Vec::new(),
        };
        let mut compared = 0;
        for (from, op) in &ops {
            // A second operation finds bits that the first left behind, and a
            // wrong type: all that change the type, and some of the others.
            let next = ops.iter().filter(|(from, _)| *from == op.ty).enumerate();
            let next = next.filter(|(i, (from, next))| *from != next.ty || i % 17 == 0);
            for ops in next
                .map(|(_, (_, next))| vec![*op, *next])
                .chain([vec![*op]])
            {
                let value = SuspendValue {
                    ops,
                    ..places(*from)
                };
                for leaf in edge {
                    let read = location(Type::I64, &value).evaluate(leaf.into());
                    assert_eq!(read, value.evaluate(leaf).into(), "{value:?} of {leaf:#x}");
                    compared += 1;
                }
            }
        }
        assert!(compared > 10_000);
        for ty in [types::F32, types::F64] {
            let value = places(ty);
            let read = location(Type::F64, &value).evaluate(u64::MAX.into());
            assert_eq!(read, value.evaluate(u64::MAX).into());
        }
    }
}
