//! The `yurt.asyncify-recipes` section of a module that Binaryen's Asyncify
//! instrumented: which locals each call saves when the guest unwinds.
//!
//! The format is described in the README of YurtOS/yurt-toolchain, "Section
//! layout". The section comes from a guest and nothing in it is trusted. The
//! digest is not compared: an embedder may have rewritten the module since it
//! was linked, and has to compare it before that. For the same reason the
//! section need not be the last one here. The records are bound to the module
//! by what such a rewrite keeps: function and global indices, the order of
//! calls, and locals.
//!
//! The decoder here accepts some compressed blocks that the README refuses,
//! such as one with reserved bits set beside the sequence tables or with more
//! literals than a block may hold. What it takes for them is limited all the
//! same, and what they hold is checked like the rest.

use crate::prelude::*;
use crate::{FuncIndex, GlobalIndex, ModuleTranslation};
use std::io::Read;
use std::sync::Arc;
use wasmparser::types::TypesRef;
use wasmparser::{
    ConstExpr, ElementItems, ExternalKind, FunctionBody, Operator, Parser, Payload, TableInit,
    TypeRef, ValType,
};

const SECTION: &str = "yurt.asyncify-recipes";
const VERSION: u32 = 4;

/// The functions of Asyncify's protocol, in the order of the section, and what
/// each writes to the state.
const CONTROLS: [(&str, Option<i32>); 5] = [
    ("asyncify_get_state", None),
    ("asyncify_start_unwind", Some(1)),
    ("asyncify_stop_unwind", Some(0)),
    ("asyncify_start_rewind", Some(2)),
    ("asyncify_stop_rewind", Some(0)),
];

/// The imports that suspend the guest by themselves.
const SUSPENDING: [(&str, &str); 2] =
    [("yurt", "syscall_fork_family"), ("yurt", "host_checkpoint")];

/// The most bytes the records may have before compression.
const MAX_RECORDS: u32 = 128 << 20;

/// The most bytes a compressed frame may refer back.
const MAX_WINDOW: u64 = 8 << 20;

/// The most locals a function may have, parameters included.
const MAX_LOCALS: usize = 50_000;

/// The records of a module, checked against it.
#[derive(Debug, PartialEq)]
pub struct YurtRecords {
    /// The global that holds Asyncify's state.
    pub state: GlobalIndex,
    /// The five functions of Asyncify's protocol, in the order of the section.
    pub controls: [FuncIndex; 5],
    /// The functions with a recorded call, by increasing index.
    pub functions: Vec<RecordedFunction>,
}

impl YurtRecords {
    /// The recorded calls of a function, at least one. A function that has some
    /// has a stock form.
    pub fn calls(&self, function: FuncIndex) -> Option<&Arc<[RecordedCall]>> {
        let index = self.functions.binary_search_by_key(&function, |f| f.index);
        Some(&self.functions[index.ok()?].calls)
    }
}

/// The records of one function.
#[derive(Debug, PartialEq)]
pub struct RecordedFunction {
    /// The function.
    pub index: FuncIndex,
    /// Its recorded calls, by increasing ordinal.
    pub calls: Arc<[RecordedCall]>,
}

/// What one call saves.
#[derive(Debug, PartialEq)]
pub struct RecordedCall {
    /// Which `call` or `call_indirect` of the function this is, from 0, in the
    /// order of the code. Those in unreachable code count.
    pub ordinal: u32,
    /// The values, in the order they are written.
    pub writes: Vec<RecordedWrite>,
}

/// One value that a call saves.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum RecordedWrite {
    /// The local with this index, parameters first.
    Local {
        /// Its index.
        index: u32,
        /// Its type.
        ty: RecordedType,
        /// Whether the guest reads the value after a rewind. If not, any bytes
        /// will do.
        live: bool,
    },
    /// An `i32` constant.
    Constant(u32),
}

/// The type of a saved local.
#[derive(Debug, Clone, Copy, PartialEq)]
#[expect(missing_docs, reason = "self-describing variants")]
pub enum RecordedType {
    I32,
    I64,
    F32,
    F64,
    V128,
}

impl RecordedType {
    fn wasm(self) -> ValType {
        match self {
            RecordedType::I32 => ValType::I32,
            RecordedType::I64 => ValType::I64,
            RecordedType::F32 => ValType::F32,
            RecordedType::F64 => ValType::F64,
            RecordedType::V128 => ValType::V128,
        }
    }
}

impl RecordedWrite {
    fn new(kind: u8, operand: u32) -> Result<Self> {
        let ty = match kind | 0x40 {
            0x7f => RecordedType::I32,
            0x7e => RecordedType::I64,
            0x7d => RecordedType::F32,
            0x7c => RecordedType::F64,
            0x7b => RecordedType::V128,
            0x41 if kind == 0x41 => return Ok(RecordedWrite::Constant(operand)),
            _ => bail!("unknown kind of write {kind:#x}"),
        };
        Ok(RecordedWrite::Local {
            index: operand,
            ty,
            live: kind & 0x40 != 0,
        })
    }

    /// How many bytes this writes.
    pub fn size(self) -> u32 {
        match self {
            RecordedWrite::Local {
                ty: RecordedType::I64 | RecordedType::F64,
                ..
            } => 8,
            RecordedWrite::Local {
                ty: RecordedType::V128,
                ..
            } => 16,
            _ => 4,
        }
    }
}

/// Reads the records of an Asyncified module, and checks them and the module.
///
/// Returns `None` for a module that exports none of Asyncify's functions. The
/// module has been validated except for its function bodies, whose compilation
/// does that.
pub(super) fn read(translation: &ModuleTranslation<'_>) -> Result<Option<YurtRecords>> {
    let mut module = Contents::default();
    for payload in Parser::new(0).parse_all(translation.wasm) {
        module.add(payload?)?;
    }
    if module.controls.iter().all(Option::is_none) {
        return Ok(None);
    }
    module
        .check(translation)
        .context("the module uses Asyncify and cannot be compiled to have its frames copied")
        .map(Some)
}

/// What the module has outside of its code.
#[derive(Default)]
struct Contents<'a> {
    sections: Vec<&'a [u8]>,
    /// What each control is exported as: a function, or something else.
    controls: [Option<Option<u32>>; 5],
    imported_functions: u32,
    imported_globals: u32,
    /// The functions of `SUSPENDING`, by increasing index.
    suspending: Vec<u32>,
    /// Functions that an element segment, an initializer or `ref.func` names.
    values: Vec<u32>,
    exported: Vec<u32>,
    start: Option<u32>,
    global_values: Vec<Option<i32>>,
}

impl<'a> Contents<'a> {
    fn add(&mut self, payload: Payload<'a>) -> Result<()> {
        match payload {
            Payload::ImportSection(imports) => {
                for import in imports.into_imports() {
                    let import = import?;
                    match import.ty {
                        TypeRef::Func(_) | TypeRef::FuncExact(_) => {
                            if SUSPENDING.contains(&(import.module, import.name)) {
                                self.suspending.push(self.imported_functions);
                            }
                            self.imported_functions += 1;
                        }
                        TypeRef::Global(_) => self.imported_globals += 1,
                        _ => {}
                    }
                }
            }
            Payload::TableSection(tables) => {
                for table in tables {
                    if let TableInit::Expr(expr) = table?.init {
                        self.initializer(expr)?;
                    }
                }
            }
            Payload::GlobalSection(globals) => {
                for global in globals {
                    let expr = global?.init_expr;
                    self.initializer(expr.clone())?;
                    let mut ops = expr.get_operators_reader();
                    self.global_values.push(match (ops.read()?, ops.read()) {
                        (Operator::I32Const { value }, Ok(Operator::End)) => Some(value),
                        _ => None,
                    });
                }
            }
            Payload::ExportSection(exports) => {
                for export in exports {
                    let export = export?;
                    let function = export.kind == ExternalKind::Func;
                    if let Some(i) = CONTROLS.iter().position(|(name, _)| *name == export.name) {
                        self.controls[i] = Some(function.then_some(export.index));
                    }
                    if function {
                        self.exported.push(export.index);
                    }
                }
            }
            Payload::StartSection { func, .. } => self.start = Some(func),
            Payload::ElementSection(elements) => {
                for element in elements {
                    match element?.items {
                        ElementItems::Functions(items) => {
                            for item in items {
                                self.values.push(item?);
                            }
                        }
                        ElementItems::Expressions(_, items) => {
                            for item in items {
                                self.initializer(item?)?;
                            }
                        }
                    }
                }
            }
            Payload::CustomSection(custom) if custom.name() == SECTION => {
                self.sections.push(custom.data());
            }
            _ => {}
        }
        Ok(())
    }

    fn initializer(&mut self, expr: ConstExpr<'_>) -> Result<()> {
        for op in expr.get_operators_reader() {
            if let Operator::RefFunc { function_index } = op? {
                self.values.push(function_index);
            }
        }
        Ok(())
    }

    fn check(mut self, translation: &ModuleTranslation<'_>) -> Result<YurtRecords> {
        let types = translation.types.as_ref().unwrap().as_ref();
        let [section] = self.sections[..] else {
            bail!(
                "it has {} {SECTION} sections and not one",
                self.sections.len()
            );
        };
        let records = decompress(section).with_context(|| format!("invalid {SECTION} section"))?;
        let mut records = Reader(&records);

        let state = records.int()?;
        let descriptor = records.int()?;
        self.check_state(types, state)?;
        ensure!(
            descriptor < types.global_count() && descriptor != state,
            "global {descriptor} cannot be Asyncify's descriptor"
        );
        let mut controls = [0; 5];
        for (i, (name, _)) in CONTROLS.iter().enumerate() {
            controls[i] = records.int()?;
            ensure!(
                self.controls[i] != Some(None),
                "its export {name} is not a function"
            );
            ensure!(
                self.controls[i] == Some(Some(controls[i]))
                    && controls[i] >= self.imported_functions,
                "function {} is not the module's own {name}",
                controls[i]
            );
        }

        let mut calls = Vec::new();
        for (index, input) in &translation.function_body_inputs {
            let index = self.imported_functions + index.as_u32();
            calls.push(self.scan(index, &input.body, state, &controls)?);
        }
        self.check_values(&controls)?;

        let count = records.count(calls.len())?;
        let mut functions = Vec::with_capacity(count);
        for _ in 0..count {
            let index = records.int()?;
            let last = functions
                .last()
                .map(|f: &RecordedFunction| f.index.as_u32());
            ensure!(last < Some(index), "function {index} is out of order");
            functions.push(
                self.function(translation, types, &calls, &controls, index, &mut records)
                    .with_context(|| format!("the records of function {index}"))?,
            );
        }
        ensure!(records.0.is_empty(), "bytes after the records");
        Ok(YurtRecords {
            state: GlobalIndex::from_u32(state),
            controls: controls.map(FuncIndex::from_u32),
            functions,
        })
    }

    /// The state starts at 0, and nothing outside of the module's own code
    /// can write it. The kernel refuses a module that exports it.
    fn check_state(&self, types: TypesRef<'_>, state: u32) -> Result<()> {
        let value = state
            .checked_sub(self.imported_globals)
            .and_then(|index| self.global_values.get(index as usize));
        // That makes it an `i32`, and the controls make it mutable.
        ensure!(
            value == Some(&Some(0)) && !types.global_at(state).shared,
            "global {state} cannot be Asyncify's state: \
             it is not an unshared i32 of the module that starts at 0"
        );
        Ok(())
    }

    /// Nothing in the module reaches a control, and nothing but a direct call
    /// reaches an import that suspends.
    fn check_values(&self, controls: &[u32; 5]) -> Result<()> {
        for function in self.values.iter().chain(&self.start) {
            ensure!(
                !controls.contains(function),
                "the module itself uses function {function}, which controls Asyncify"
            );
        }
        for function in self.values.iter().chain(&self.exported) {
            ensure!(
                self.suspending.binary_search(function).is_err(),
                "import {function} suspends, and is used other than in a direct call"
            );
        }
        Ok(())
    }

    /// Checks the body of a function. Returns how many `call` and
    /// `call_indirect` instructions it has, reachable or not.
    fn scan(
        &mut self,
        function: u32,
        body: &FunctionBody<'_>,
        state: u32,
        controls: &[u32; 5],
    ) -> Result<u32> {
        let mut calls = 0;
        let mut constant = None;
        let mut stores = Vec::new();
        let mut ops = body.get_operators_reader()?;
        while !ops.eof() {
            let last = constant.take();
            match ops.read()? {
                Operator::I32Const { value } => constant = Some(value),
                // The engine does not support the atomic ones.
                Operator::GlobalSet { global_index } if global_index == state => stores.push(last),
                Operator::Call { function_index } => {
                    calls += 1;
                    ensure!(
                        !controls.contains(&function_index),
                        "the module itself calls function {function_index}, \
                         which controls Asyncify"
                    );
                }
                Operator::CallIndirect { .. } => calls += 1,
                Operator::RefFunc { function_index } => self.values.push(function_index),
                // The toolchain makes no records for a module with one of these.
                Operator::ReturnCall { .. }
                | Operator::ReturnCallIndirect { .. }
                | Operator::ReturnCallRef { .. }
                | Operator::CallRef { .. }
                | Operator::ContNew { .. }
                | Operator::ContBind { .. }
                | Operator::Suspend { .. }
                | Operator::Resume { .. }
                | Operator::ResumeThrow { .. }
                | Operator::ResumeThrowRef { .. }
                | Operator::Switch { .. } => bail!(
                    "function {function} has a tail call, a `call_ref` \
                     or a stack-switching instruction"
                ),
                _ => {}
            }
        }
        // One function can be two controls, if they write the same.
        let mut control = false;
        for ((name, value), index) in CONTROLS.iter().zip(controls) {
            if *index == function {
                control = true;
                ensure!(
                    stores.iter().all(|store| store == value)
                        && stores.is_empty() == value.is_none(),
                    "{name} does not write to the state what it should"
                );
            }
        }
        ensure!(
            control || stores.is_empty(),
            "function {function} writes Asyncify's state"
        );
        // What it calls would run in a form for the state before.
        ensure!(
            !control || calls == 0,
            "function {function} controls Asyncify and calls a function"
        );
        Ok(calls)
    }

    fn function(
        &self,
        translation: &ModuleTranslation<'_>,
        types: TypesRef<'_>,
        calls: &[u32],
        controls: &[u32; 5],
        index: u32,
        records: &mut Reader<'_>,
    ) -> Result<RecordedFunction> {
        let defined = index
            .checked_sub(self.imported_functions)
            .filter(|defined| (*defined as usize) < calls.len())
            .context("the module does not define it")?;
        let calls = calls[defined as usize];
        ensure!(!controls.contains(&index), "it controls Asyncify");
        let stated = records.int()?;
        ensure!(stated == calls, "it has {calls} calls and not {stated}");

        let ty = types[types.core_function_at(index)].unwrap_func();
        let mut locals = ty.params().to_vec();
        let input = &translation.function_body_inputs[crate::DefinedFuncIndex::from_u32(defined)];
        for group in input.body.get_locals_reader()? {
            let (count, ty) = group?;
            // The body is validated later, with the same limit.
            ensure!(
                count as usize <= MAX_LOCALS.saturating_sub(locals.len()),
                "it has more than {MAX_LOCALS} locals"
            );
            locals.resize(locals.len() + count as usize, ty);
        }

        let count = records.count(calls as usize)?;
        ensure!(count > 0, "nothing is recorded");
        let mut recorded = Vec::with_capacity(count);
        for _ in 0..count {
            let ordinal = records.int()?;
            let last = recorded.last().map(|call: &RecordedCall| call.ordinal);
            ensure!(
                ordinal < calls && last < Some(ordinal),
                "call {ordinal} is out of order"
            );
            // A write takes at least two bytes.
            let count = records.count(records.0.len() / 2)?;
            ensure!(count > 0, "nothing is recorded");
            let mut writes = Vec::with_capacity(count);
            let mut cursor = 0;
            for _ in 0..count {
                let write = RecordedWrite::new(records.byte()?, records.int()?)?;
                if let RecordedWrite::Local { index, ty, .. } = write {
                    ensure!(
                        locals.get(index as usize) == Some(&ty.wasm()),
                        "call {ordinal} saves local {index} as an {ty:?}, which it is not"
                    );
                }
                cursor += write.size();
                writes.push(write);
            }
            ensure!(
                records.int()? == cursor,
                "the final cursor of call {ordinal} is not after its writes"
            );
            recorded.push(RecordedCall { ordinal, writes });
        }
        Ok(RecordedFunction {
            index: FuncIndex::from_u32(index),
            calls: recorded.into(),
        })
    }
}

/// Returns the records that the section holds. The limits are checked before
/// room is made for what they limit, and no more is decoded than is declared.
fn decompress(section: &[u8]) -> Result<Vec<u8>> {
    let mut section = Reader(section);
    let version = section.int()?;
    ensure!(version == VERSION, "unsupported version {version}");
    let _digest = section.take(32)?;
    let length = section.int()?;
    ensure!(
        length <= MAX_RECORDS,
        "{length} bytes of records are more than {MAX_RECORDS}"
    );
    let mut frame = section.0;
    // No checksum, no dictionary, and neither of the two bits without a use.
    ensure!(
        frame
            .get(4)
            .is_some_and(|descriptor| descriptor & 0x1f == 0),
        "unsupported Zstandard frame"
    );
    let decoder =
        ruzstd::decoding::StreamingDecoder::new_with_max_window_size(&mut frame, MAX_WINDOW)
            .map_err(|e| format_err!("invalid Zstandard frame: {e}"))?;
    // This is 0 if the frame does not state it. There are no empty records.
    let stated = decoder.decoder.content_size();
    ensure!(
        stated == u64::from(length) && length > 0,
        "the Zstandard frame states {stated} bytes, and the section {length}"
    );
    let mut records = Vec::new();
    decoder
        .take(u64::from(length) + 1)
        .read_to_end(&mut records)
        .map_err(|e| format_err!("invalid Zstandard frame: {e}"))?;
    ensure!(
        records.len() == length as usize,
        "the Zstandard frame does not hold the {length} bytes it states"
    );
    ensure!(frame.is_empty(), "bytes after the Zstandard frame");
    Ok(records)
}

/// Reads of untrusted bytes.
struct Reader<'a>(&'a [u8]);

impl<'a> Reader<'a> {
    fn take(&mut self, len: usize) -> Result<&'a [u8]> {
        let (head, rest) = self.0.split_at_checked(len).context("truncated")?;
        self.0 = rest;
        Ok(head)
    }

    fn byte(&mut self) -> Result<u8> {
        Ok(self.take(1)?[0])
    }

    /// An unsigned LEB128 number of 32 bits in its shortest form.
    fn int(&mut self) -> Result<u32> {
        let mut value = 0;
        for shift in [0, 7, 14, 21, 28] {
            let byte = self.byte()?;
            ensure!(shift < 28 || byte < 0x10, "a number over 32 bits");
            value |= u32::from(byte & 0x7f) << shift;
            if byte < 0x80 {
                ensure!(shift == 0 || byte != 0, "a number not in its shortest form");
                break;
            }
        }
        Ok(value)
    }

    /// A count of what there can be at most `max` of.
    fn count(&mut self, max: usize) -> Result<usize> {
        let count = self.int()? as usize;
        ensure!(count <= max, "a count exceeds {max}");
        Ok(count)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{ModuleEnvironment, ModuleTypesBuilder, StaticModuleIndex, Tunables};
    use wasmparser::{Validator, WasmFeatures};

    const HEAD: &str = r#"
        (import "yurt" "host_checkpoint" (func $checkpoint (result i32)))
        (import "env" "other" (func $other))
        (global $unused i32 (i32.const 7))
        (global $state (mut i32) (i32.const 0))
        (global $descriptor (mut i32) (i32.const 0))
        (table $t 4 funcref)
        (type $empty (func))
        (func $get (export "asyncify_get_state") (result i32) global.get $state)
        (func $stop (export "asyncify_stop_unwind") (export "asyncify_stop_rewind")
            i32.const 0
            global.set $state)
        (func $start_unwind (export "asyncify_start_unwind") (param i32)
            i32.const 1
            global.set $state
            local.get 0
            global.set $descriptor)
        (func $start_rewind (export "asyncify_start_rewind") (param i32)
            i32.const 2
            global.set $state
            local.get 0
            global.set $descriptor)
        (func $guest (param i32 f64) (local i64 f32 f32 externref)
            call $checkpoint
            drop
            unreachable
            i32.const 0
            call_indirect (type $empty)
            call $other)
        (func $leaf)
    "#;

    /// The state, the descriptor, the controls, and one function: `$guest`,
    /// index 6, with three calls, of which the first and the last are recorded.
    const RECORDS: &[u8] = &[
        1, 2, 2, 4, 3, 5, 3, 1, //
        6, 3, 2, //
        0, 3, 0x41, 0, 0x7f, 0, 0x3c, 1, 16, //
        2, 4, 0x41, 1, 0x7e, 2, 0x7d, 4, 0x3d, 3, 20,
    ];

    fn frame(records: &[u8]) -> Vec<u8> {
        // One segment, with its size in four bytes and one stored block.
        let mut frame = vec![0x28, 0xb5, 0x2f, 0xfd, 0xa0];
        frame.extend((records.len() as u32).to_le_bytes());
        frame.extend(&((records.len() as u32) << 3 | 1).to_le_bytes()[..3]);
        frame.extend(records);
        frame
    }

    fn leb(mut value: u32) -> Vec<u8> {
        let mut bytes = Vec::new();
        while value >= 0x80 {
            bytes.push(value as u8 | 0x80);
            value >>= 7;
        }
        bytes.push(value as u8);
        bytes
    }

    fn section(length: u32, frame: &[u8]) -> Vec<u8> {
        [&[4][..], &[0; 32], &leb(length), frame].concat()
    }

    fn append(module: &mut Vec<u8>, payload: &[u8]) {
        let name = [&[SECTION.len() as u8], SECTION.as_bytes()].concat();
        module.push(0);
        module.extend(leb((name.len() + payload.len()) as u32));
        module.extend(name);
        module.extend(payload);
    }

    fn translate(module: &[u8], copy_frames: bool) -> Result<Option<YurtRecords>> {
        let mut tunables = Tunables::default_u64();
        tunables.yurt_copy_frames = copy_frames;
        let mut validator = Validator::new_with_features(WasmFeatures::all());
        let mut types = ModuleTypesBuilder::new(&validator);
        let env = ModuleEnvironment::new(
            &tunables,
            &mut validator,
            &mut types,
            StaticModuleIndex::from_u32(0),
        );
        Ok(env.translate(Parser::new(0), module)?.yurt_records)
    }

    /// `HEAD` with `text` after it and these records.
    fn with(text: &str, records: &[u8]) -> Result<Option<YurtRecords>> {
        read_wat(&format!("(module {HEAD} {text})"), records)
    }

    fn read_wat(wat: &str, records: &[u8]) -> Result<Option<YurtRecords>> {
        let mut module = wat::parse_str(wat).unwrap();
        append(&mut module, &section(records.len() as u32, &frame(records)));
        translate(&module, true)
    }

    #[track_caller]
    fn refused(result: Result<Option<YurtRecords>>, reason: &str) {
        let error = format!("{:?}", result.expect_err("accepted"));
        assert!(error.contains(reason), "`{reason}` is not in: {error}");
    }

    #[test]
    fn reads_records() {
        let local = |index, ty, live| RecordedWrite::Local { index, ty, live };
        let expected = YurtRecords {
            state: GlobalIndex::from_u32(1),
            controls: [2, 4, 3, 5, 3].map(FuncIndex::from_u32),
            functions: vec![RecordedFunction {
                index: FuncIndex::from_u32(6),
                calls: Arc::new([
                    RecordedCall {
                        ordinal: 0,
                        writes: vec![
                            RecordedWrite::Constant(0),
                            local(0, RecordedType::I32, true),
                            local(1, RecordedType::F64, false),
                        ],
                    },
                    RecordedCall {
                        ordinal: 2,
                        writes: vec![
                            RecordedWrite::Constant(1),
                            local(2, RecordedType::I64, true),
                            local(4, RecordedType::F32, true),
                            local(3, RecordedType::F32, false),
                        ],
                    },
                ]),
            }],
        };
        assert_eq!(with("", RECORDS).unwrap(), Some(expected));
        assert!(with("", &[1, 2, 2, 4, 3, 5, 3, 0]).unwrap().is_some());
    }

    /// 16 bytes, wherever the values before it end.
    #[test]
    fn reads_vectors() {
        let module = format!("(module {HEAD})").replace("externref)", "externref v128 v128)");
        let records = |last: u8, cursor: u8| {
            let writes = [0x41, 0, 0x7b, 6, 0x3b, last, 0x7f, 0, cursor];
            [&RECORDS[..10], &[1, 0, 4], &writes].concat()
        };
        let read = read_wat(&module, &records(7, 40)).unwrap().unwrap();
        let local = |index, ty, live| RecordedWrite::Local { index, ty, live };
        let expected = [
            RecordedWrite::Constant(0),
            local(6, RecordedType::V128, true),
            local(7, RecordedType::V128, false),
            local(0, RecordedType::I32, true),
        ];
        assert_eq!(read.functions[0].calls[0].writes, expected);
        assert_eq!(expected.map(RecordedWrite::size), [4, 16, 16, 4]);

        refused(read_wat(&module, &records(7, 24)), "the final cursor");
        refused(read_wat(&module, &records(2, 40)), "local 2 as an V128");
        refused(read_wat(&module, &records(5, 40)), "local 5 as an V128");
    }

    #[test]
    fn only_asyncified_modules() {
        let plain = wat::parse_str("(module (func (export \"_start\")))").unwrap();
        assert_eq!(translate(&plain, true).unwrap(), None);
        // The section alone does not make one.
        let mut other = plain;
        append(&mut other, &[]);
        assert_eq!(translate(&other, true).unwrap(), None);

        // Without the setting nothing is looked at.
        let module = wat::parse_str(format!("(module {HEAD})")).unwrap();
        assert_eq!(translate(&module, false).unwrap(), None);
        refused(translate(&module, true), "it has 0 yurt.asyncify-recipes");
        let mut twice = module;
        let payload = section(RECORDS.len() as u32, &frame(RECORDS));
        append(&mut twice, &payload);
        translate(&twice, true).unwrap().unwrap();
        append(&mut twice, &payload);
        refused(translate(&twice, true), "it has 2 yurt.asyncify-recipes");
    }

    #[test]
    fn refuses_controls() {
        for (name, _) in CONTROLS {
            let export = format!("(export \"{name}\")");
            let wat = format!("(module {HEAD})");
            assert!(wat.contains(&export));
            // Missing, not a function, and another function.
            let reason = format!("is not the module's own {name}");
            let without = wat.replace(&export, "");
            refused(read_wat(&without, RECORDS), &reason);
            let export = |other: &str| {
                let other = format!("(export \"{name}\" ({other})) )");
                without.trim_end_matches(')').to_string() + &other
            };
            refused(read_wat(&export("func $leaf"), RECORDS), &reason);
            // No index in the records makes the export of a global a function.
            let at = 2 + CONTROLS.iter().position(|c| c.0 == name).unwrap();
            for index in [
                vec![RECORDS[at]],
                vec![0],
                vec![0xff, 0xff, 0xff, 0xff, 0x0f],
            ] {
                let records = [&RECORDS[..at], &index, &RECORDS[at + 1..]].concat();
                refused(
                    read_wat(&export("global $unused"), &records),
                    &format!("its export {name} is not a function"),
                );
            }
        }
        // One of them alone makes the module an Asyncified one.
        let one = "(module (global (export \"asyncify_get_state\") i32 (i32.const 0)))";
        refused(translate(&wat::parse_str(one).unwrap(), true), "it has 0");

        // An imported control.
        let wat = format!("(module {HEAD})")
            .replace("(export \"asyncify_get_state\")", "")
            .replace(
                "(type $empty (func))",
                "(export \"asyncify_get_state\" (func $other)) (type $empty (func))",
            );
        let mut records = RECORDS.to_vec();
        records[2] = 1;
        refused(read_wat(&wat, &records), "own asyncify_get_state");
    }

    #[test]
    fn refuses_state() {
        let head = format!("(module {HEAD})");
        let set = "i32.const 1\n            global.set $state";
        assert!(head.contains(set));
        for (from, to, reason) in [
            (
                "$state (mut i32) (i32.const 0)",
                "$state (mut i32) (i32.const 1)",
                "starts at 0",
            ),
            (
                "$state (mut i32) (i32.const 0)",
                "$state (shared mut i32) (i32.const 0)",
                "unshared",
            ),
            (
                "$state (mut i32) (i32.const 0)",
                "$state (mut i32) (i32.add (i32.const 0) (i32.const 0))",
                "starts at 0",
            ),
            (
                set,
                "i32.const 2 global.set $state",
                "asyncify_start_unwind does not write",
            ),
            (
                set,
                "i32.const 1 nop global.set $state",
                "asyncify_start_unwind does not write",
            ),
            (set, "nop", "asyncify_start_unwind does not write"),
            (
                "global.get $state)",
                "i32.const 0 global.set $state global.get $state)",
                "asyncify_get_state does not write",
            ),
            (
                "(func $leaf)",
                "(func $leaf i32.const 0 global.set $state)",
                "function 7 writes Asyncify's state",
            ),
        ] {
            assert!(head.contains(from), "{from}");
            refused(read_wat(&head.replace(from, to), RECORDS), reason);
        }
        // A constant, one that is imported, one that does not exist, and the
        // descriptor.
        let mut records = RECORDS.to_vec();
        for state in [0, 3, 0x7f] {
            records[0] = state;
            refused(with("", &records), "cannot be Asyncify's state");
        }
        let imported = head.replace(
            "(import \"env\" \"other\"",
            "(import \"env\" \"g\" (global (mut i32))) (import \"env\" \"other\"",
        );
        records[0] = 0;
        refused(read_wat(&imported, &records), "cannot be Asyncify's state");
        records[0] = 1;
        for descriptor in [1, 3] {
            records[1] = descriptor;
            refused(with("", &records), "cannot be Asyncify's descriptor");
        }
        let long = head.replace(
            "$state (mut i32) (i32.const 0)",
            "$state (mut i64) (i64.const 0)",
        );
        let long = long.replace("(result i32) global.get $state", "(result i32) i32.const 0");
        let long = long.replace("global.set $state", "drop");
        refused(read_wat(&long, RECORDS), "cannot be Asyncify's state");
    }

    #[test]
    fn refuses_uses_of_controls_and_suspending_imports() {
        for name in ["$get", "$stop", "$start_unwind", "$start_rewind"] {
            for text in [
                format!("(func unreachable call {name})"),
                // An exported function needs no other declaration.
                format!("(func (drop (ref.func {name})))"),
                format!("(elem func {name})"),
                format!("(elem funcref (ref.func {name}))"),
                format!("(global funcref (ref.func {name}))"),
                format!("(table 1 funcref (ref.func {name}))"),
            ] {
                refused(with(&text, RECORDS), "which controls Asyncify");
            }
        }
        refused(with("(start $stop)", RECORDS), "which controls Asyncify");
        for call in ["call $leaf", "(call_indirect (i32.const 0))"] {
            let set = "global.set $descriptor)";
            let calls = HEAD.replacen(set, &format!("global.set $descriptor {call})"), 1);
            assert_ne!(calls, HEAD);
            refused(
                read_wat(&format!("(module {calls})"), RECORDS),
                "controls Asyncify and calls a function",
            );
        }
        let twice = "(elem func $checkpoint2)";
        let head = HEAD.replace(
            "(import \"env\" \"other\"",
            "(import \"yurt\" \"host_checkpoint\" (func $checkpoint2 (result i32)))
             (import \"env\" \"other\"",
        );
        let mut records = RECORDS.to_vec();
        for at in 2..=6 {
            records[at] += 1;
        }
        records[8] += 1;
        let twice = read_wat(&format!("(module {head} {twice})"), &records);
        refused(twice, "import 1 suspends");
        for text in [
            "(elem (table $t) (i32.const 0) func $leaf $checkpoint)",
            "(elem func $checkpoint)",
            "(elem declare func $checkpoint)",
            "(global funcref (ref.func $checkpoint))",
            "(table 1 funcref (ref.func $checkpoint))",
            "(export \"a\" (func $checkpoint))",
        ] {
            refused(with(text, RECORDS), "import 0 suspends");
        }
        let fork = format!("(module {HEAD} (elem func $checkpoint))");
        let fork = fork.replace("host_checkpoint", "syscall_fork_family");
        refused(read_wat(&fork, RECORDS), "import 0 suspends");
        // The same for other functions, and direct calls of the import.
        for text in [
            "(elem func $other $leaf $guest)",
            "(global funcref (ref.func $other))",
            "(export \"a\" (func $other))",
            "(start $leaf)",
            "(func (result i32) call $checkpoint)",
        ] {
            with(text, RECORDS).unwrap().unwrap();
        }
    }

    #[test]
    fn refuses_instructions_that_have_no_records() {
        let body = "call $checkpoint\n            drop";
        for (extra, types) in [
            ("return_call $leaf", ""),
            ("i32.const 0 return_call_indirect (type $empty)", ""),
            ("ref.null $empty return_call_ref $empty", ""),
            ("ref.null $empty call_ref $empty", ""),
            (
                "ref.null $empty cont.new $k drop",
                "(type $k (cont $empty))",
            ),
            (
                "ref.null $k cont.bind $k $k drop",
                "(type $k (cont $empty))",
            ),
            ("ref.null $k resume $k", "(type $k (cont $empty))"),
            ("suspend $e", "(tag $e)"),
        ] {
            let module = |function: &str| {
                let head = format!("(module {HEAD} {types})");
                if function == "$guest" {
                    head.replace(body, &format!("{body} {extra}"))
                } else {
                    head.replace("(func $leaf)", &format!("(func $leaf {extra})"))
                }
            };
            for function in ["$guest", "$leaf"] {
                refused(read_wat(&module(function), RECORDS), "has a tail call");
            }
        }
    }

    #[test]
    fn refuses_records() {
        let change = |at: usize, value: u8| {
            let mut records = RECORDS.to_vec();
            assert_ne!(records[at], value);
            records[at] = value;
            with("", &records)
        };
        refused(change(7, 0), "bytes after the records");
        refused(change(7, 2), "truncated");
        refused(change(7, 6), "truncated");
        refused(change(7, 7), "a count exceeds 6");
        refused(change(7, 0x7f), "a count exceeds");
        refused(change(8, 1), "the module does not define it");
        refused(change(8, 8), "the module does not define it");
        refused(change(8, 2), "it controls Asyncify");
        refused(change(8, 7), "it has 0 calls and not 3");
        refused(change(9, 4), "it has 3 calls and not 4");
        refused(change(10, 0), "nothing is recorded");
        refused(change(10, 4), "a count exceeds 3");
        refused(change(11, 3), "call 3 is out of order");
        refused(change(20, 0), "call 0 is out of order");
        refused(change(12, 0), "nothing is recorded");
        refused(change(12, 0x7f), "a count exceeds");
        for kind in [0x7a, 0x6f, 0x01, 0x3a, 0x80, 0xff] {
            refused(change(15, kind), "unknown kind of write");
        }
        // The wrong type, a local that does not exist, and a reference.
        refused(change(15, 0x7d), "saves local 0 as an F32");
        refused(change(15, 0x3e), "saves local 0 as an I64");
        refused(change(16, 6), "saves local 6");
        refused(change(16, 5), "saves local 5");
        refused(change(19, 12), "the final cursor of call 0");
        // The largest index, which `FuncIndex` cannot hold.
        let largest = [
            &RECORDS[..8],
            &[0xff, 0xff, 0xff, 0xff, 0x0f],
            &RECORDS[9..],
        ]
        .concat();
        refused(with("", &largest), "the module does not define it");
        // Functions twice, and numbers that are too long or too large.
        let mut twice = RECORDS.to_vec();
        twice[7] = 2;
        twice.extend(&RECORDS[8..]);
        refused(with("", &twice), "function 6 is out of order");
        let state = |bytes: &[u8]| with("", &[bytes, &RECORDS[1..]].concat());
        refused(state(&[0x81, 0]), "a number not in its shortest form");
        refused(
            state(&[0xff, 0xff, 0xff, 0xff, 0x1f]),
            "a number over 32 bits",
        );
        refused(
            state(&[0xff, 0xff, 0xff, 0xff, 0x8f]),
            "a number over 32 bits",
        );
        for length in 0..RECORDS.len() {
            with("", &RECORDS[..length]).expect_err("truncated records");
        }
    }

    /// The bodies are validated only after this, so the reader has a limit.
    #[test]
    fn refuses_too_many_locals() {
        for (count, accepted) in [(50_000, true), (50_001, false)] {
            // `$guest` has two parameters and four other locals.
            let locals = "i64 ".repeat(count - 6);
            let wat = format!("(module {HEAD})");
            let wat = wat.replace("f32 externref)", &format!("f32 externref {locals})"));
            let result = read_wat(&wat, RECORDS);
            if accepted {
                result.unwrap().unwrap();
            } else {
                refused(result, "more than 50000 locals");
            }
        }
    }

    #[test]
    fn refuses_frames() {
        let module = wat::parse_str(format!("(module {HEAD})")).unwrap();
        let read = |payload: &[u8]| {
            let mut module = module.clone();
            append(&mut module, payload);
            translate(&module, true)
        };
        let length = RECORDS.len() as u32;
        let good = frame(RECORDS);
        read(&section(length, &good)).unwrap().unwrap();
        let mut version = section(length, &good);
        for other in [0, 3, 5] {
            version[0] = other;
            refused(read(&version), "unsupported version");
        }
        refused(read(&section(length + 1, &good)), "states 31 bytes");
        refused(
            read(&section(MAX_RECORDS + 1, &good)),
            "are more than 134217728",
        );
        refused(read(&section(0, &frame(&[]))), "states 0 bytes");
        let second = [&good[..], &good].concat();
        refused(
            read(&section(length, &second)),
            "bytes after the Zstandard frame",
        );
        // A checksum, a dictionary, a reserved and an unused bit.
        for bit in [4, 1, 8, 16] {
            let mut flags = good.clone();
            flags[4] |= bit;
            refused(
                read(&section(length, &flags)),
                "unsupported Zstandard frame",
            );
        }
        // A skippable frame.
        let skip = [&[0x50, 0x2a, 0x4d, 0x18, 0, 0, 0, 0][..], &good].concat();
        refused(read(&section(length, &skip)), "invalid Zstandard frame");
        // A window, stated apart from the size: the largest, and one more.
        for (window, fits) in [(13 << 3, true), (13 << 3 | 1, false)] {
            let mut frame = good.clone();
            frame[4] = 0x80;
            frame.insert(5, window);
            let result = read(&section(length, &frame));
            if fits {
                result.unwrap().unwrap();
            } else {
                refused(result, "invalid Zstandard frame");
            }
        }
        // It does not state its size.
        let mut unstated = good.clone();
        unstated.drain(5..9);
        unstated.insert(5, 0);
        unstated[4] = 0;
        refused(read(&section(length, &unstated)), "states 0 bytes");
        // It holds more, and fewer, than it states.
        for stated in [length - 1, length + 1] {
            let mut frame = good.clone();
            frame[5] = stated as u8;
            read(&section(stated, &frame)).expect_err("another size");
        }
        // A frame that repeats a byte for more than it states.
        let mut bomb = good[..5].to_vec();
        bomb.extend((1u32 << 20).to_le_bytes());
        for _ in 0..1000 {
            bomb.extend(&((128u32 << 10) << 3 | 2).to_le_bytes()[..3]);
            bomb.push(0);
        }
        refused(
            read(&section(1 << 20, &bomb)),
            "does not hold the 1048576 bytes",
        );
        for length in 0..section(RECORDS.len() as u32, &good).len() {
            let payload = section(RECORDS.len() as u32, &good);
            read(&payload[..length]).expect_err("truncated section");
        }
    }

    /// A module with 200 more functions, and its records compressed like those
    /// of a real guest: with coded literals and sequences.
    fn compressed(level: i32) -> (Vec<u8>, Vec<u8>) {
        let mut text = String::new();
        let mut records = RECORDS.to_vec();
        for i in 0..200 {
            text += "(func (param i32 i64 f32 f64)
                call $checkpoint drop i32.const 0 call_indirect (type $empty))";
            records.extend(leb(8 + i));
            records.extend([2, 2]);
            for call in 0..2 {
                records.extend([call, 3, 0x41]);
                records.extend(leb(i * 7919 % 1009));
                let first = (i * 31 + u32::from(call)) % 7 % 4;
                let mut cursor = 4;
                for local in [first, (first + 1) % 4] {
                    let live = if i % 3 == 0 { 0 } else { 0x40 };
                    records.extend([[0x3f, 0x3e, 0x3d, 0x3c][local as usize] | live]);
                    records.extend([local as u8]);
                    cursor += [4, 8, 4, 8][local as usize];
                }
                records.extend([cursor]);
            }
        }
        // 201 functions take two bytes to count.
        records.splice(7..8, leb(201));
        let module = wat::parse_str(format!("(module {HEAD} {text})")).unwrap();
        let frame = zstd::bulk::compress(&records, level).unwrap();
        // The first block, after the size in two bytes, is a compressed one.
        assert_eq!(frame[7] >> 1 & 3, 2);
        assert!(frame.len() < records.len() / 2);
        (module, section(records.len() as u32, &frame))
    }

    #[test]
    fn reads_compressed_records() {
        let mut all = Vec::new();
        for level in [1, 9, 19] {
            let (mut module, payload) = compressed(level);
            append(&mut module, &payload);
            all.push(translate(&module, true).unwrap().unwrap());
        }
        assert_eq!(all[0].functions.len(), 201);
        assert_eq!(all[0].functions[200].index.as_u32(), 207);
        assert_eq!(all[0], all[1]);
        assert_eq!(all[0], all[2]);
    }

    /// No damage to a section makes the reader panic, or accept records that
    /// name what the module does not have.
    #[test]
    fn damaged_sections() {
        let stored = section(RECORDS.len() as u32, &frame(RECORDS));
        let small = wat::parse_str(format!("(module {HEAD})")).unwrap();
        let (large, coded) = compressed(9);
        // Whether it is accepted.
        let read = |large_module: bool, payload: &[u8]| {
            let (module, functions) = if large_module {
                (&large, 201)
            } else {
                (&small, 1)
            };
            let mut module = module.clone();
            append(&mut module, payload);
            let Ok(records) = translate(&module, true) else {
                return false;
            };
            for function in records.unwrap().functions {
                let index = function.index.as_u32();
                assert!(index == 6 || (8..7 + functions).contains(&index));
                // Of `$guest`, whose last local is a reference, or another.
                let (calls, locals) = if index == 6 { (3, 5) } else { (2, 4) };
                for call in &*function.calls {
                    assert!(call.ordinal < calls);
                    for write in &call.writes {
                        if let RecordedWrite::Local { index, .. } = write {
                            assert!(*index < locals);
                        }
                    }
                }
            }
            true
        };
        // The digest is not compared, so damage to it is accepted.
        for (large_module, payload) in [(false, &stored), (true, &coded)] {
            let mut payload = payload.clone();
            payload[1] ^= 1;
            assert!(read(large_module, &payload));
        }
        arbtest::arbtest(|u| {
            let large_module = u.arbitrary()?;
            let mut payload = if large_module { &coded } else { &stored }.clone();
            for _ in 0..u.int_in_range(1..=4)? {
                let at = u.choose_index(payload.len())?;
                match u.int_in_range(0..=2)? {
                    0 => payload[at] = u.arbitrary()?,
                    1 => payload.insert(at, u.arbitrary()?),
                    _ => drop(payload.remove(at)),
                }
            }
            read(large_module, &payload);
            Ok(())
        });
    }
}
