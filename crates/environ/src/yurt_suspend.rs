//! The `.wasmtime.yurt.suspend` section: where the values are that a guest
//! saves when it is suspended, for each call at which it can be.
//!
//! This module writes the section and reads it. Both check every location, so
//! that a mistake elsewhere cannot make a copy read outside of a frame or a
//! register that the call did not preserve.
//!
//! # Format
//!
//! All integers are little-endian `u32`s. First the number of functions, saved
//! registers and calls. Then these arrays, where an end is an index into the
//! array it is about, and the start is the end of the entry before:
//!
//! * per function, by increasing address: its start and its end in the text
//!   section, the size of its frame, the end of its saved registers and the
//!   end of its calls
//! * per saved register: its number, plus 256 for a float register, and the
//!   offset of its copy from the frame pointer
//! * per call, by increasing address: the return address from the start of the
//!   function, and the end of its values
//!
//! The rest are the values, one after the other. A value starts with a byte:
//! its type in bits 0 and 1 (`i32`, `i64`, `f32`, `f64`), what kind of place
//! it comes from in bits 2 and 3 (a constant, an integer register, a float
//! register, the frame) and the number of operations in the rest. Then the
//! constant (LEB128), the number of the register (a byte) or the offset from
//! the frame pointer (signed LEB128). If there are operations, the type of
//! what is at the place follows, and each operation is its kind, plus 128 if
//! the constant is the first operand, its type, and the constant (LEB128).
//!
//! A `v128` has type 0 and 15 operations, which no other value has. It has no
//! operations, and its constant is zero-extended.

use crate::bytes;
use crate::prelude::*;
use alloc::vec::Vec;
use core::ops::Range;
use object::{LittleEndian, U32};
#[cfg(feature = "compile")]
use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};
use target_lexicon::Architecture;

type U32s<'a> = &'a [U32<LittleEndian>];

/// A register that a call preserves, by its hardware number.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[expect(missing_docs, reason = "self-describing variants")]
pub enum Register {
    Int(u8),
    Float(u8),
}

/// The type of a value or of an operation's result.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[expect(missing_docs, reason = "self-describing variants")]
pub enum Type {
    I32,
    I64,
    F32,
    F64,
    I8,
    I16,
    V128,
}

impl Type {
    const ALL: [Type; 7] = [
        Type::I32,
        Type::I64,
        Type::F32,
        Type::F64,
        Type::I8,
        Type::I16,
        Type::V128,
    ];

    /// The number of bytes of a value.
    pub fn size(self) -> u32 {
        match self {
            Type::I8 => 1,
            Type::I16 => 2,
            Type::I32 | Type::F32 => 4,
            Type::I64 | Type::F64 => 8,
            Type::V128 => 16,
        }
    }

    /// For types of at most 64 bits, as the next one.
    fn truncate(self, bits: u64) -> u64 {
        bits & (u64::MAX >> (64 - 8 * self.size()))
    }

    fn sign_extend(self, bits: u64) -> u64 {
        let unused = 64 - 8 * self.size();
        ((bits << unused) as i64 >> unused) as u64
    }

    fn is_float(self) -> bool {
        matches!(self, Type::F32 | Type::F64)
    }
}

/// What a value of type `V128` has for the number of operations.
const VECTOR: u8 = 15;

/// Where a value is while the call runs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Place {
    /// Nowhere: it has these bits.
    Constant(u64),
    /// In a register.
    Register(Register),
    /// In the frame, at this offset from the frame pointer.
    Frame(i32),
}

/// The operations of [`Op`]: the Cranelift instructions of the same names.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[expect(missing_docs, reason = "self-describing variants")]
pub enum OpKind {
    Uextend,
    Sextend,
    Ireduce,
    Bnot,
    Ineg,
    Iadd,
    Isub,
    Imul,
    Band,
    Bor,
    Bxor,
    Ishl,
    Ushr,
    Sshr,
}

impl OpKind {
    const ALL: [OpKind; 14] = [
        OpKind::Uextend,
        OpKind::Sextend,
        OpKind::Ireduce,
        OpKind::Bnot,
        OpKind::Ineg,
        OpKind::Iadd,
        OpKind::Isub,
        OpKind::Imul,
        OpKind::Band,
        OpKind::Bor,
        OpKind::Bxor,
        OpKind::Ishl,
        OpKind::Ushr,
        OpKind::Sshr,
    ];
}

/// An operation on one integer and at most one constant.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Op {
    /// Which operation.
    pub kind: OpKind,
    /// The type of the result.
    pub ty: Type,
    /// The other operand; 0 if there is none.
    pub constant: u64,
    /// Whether the constant is the first operand.
    pub constant_first: bool,
}

impl Op {
    fn evaluate(&self, from: Type, value: u64) -> u64 {
        let (a, b) = if self.constant_first {
            (self.constant, value)
        } else {
            (value, self.constant)
        };
        // A shift by the width or more shifts by the remainder.
        let shift = (b % u64::from(8 * self.ty.size())) as u32;
        let result = match self.kind {
            OpKind::Uextend | OpKind::Ireduce => value,
            OpKind::Sextend => from.sign_extend(value),
            OpKind::Bnot => !value,
            OpKind::Ineg => value.wrapping_neg(),
            OpKind::Iadd => a.wrapping_add(b),
            OpKind::Isub => a.wrapping_sub(b),
            OpKind::Imul => a.wrapping_mul(b),
            OpKind::Band => a & b,
            OpKind::Bor => a | b,
            OpKind::Bxor => a ^ b,
            OpKind::Ishl => a << shift,
            OpKind::Ushr => a >> shift,
            OpKind::Sshr => (self.ty.sign_extend(a) as i64 >> shift) as u64,
        };
        self.ty.truncate(result)
    }
}

/// How to compute one value that a call saves.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Value {
    /// The type of the value: `I32`, `I64`, `F32`, `F64` or `V128`.
    pub ty: Type,
    /// Where the operations start.
    pub place: Place,
    /// The type of what is at `place`.
    pub place_ty: Type,
    /// What to do with it, first operation first.
    pub ops: Vec<Op>,
}

impl Value {
    /// The value's bits, zero-extended, given those at `place`. Bits beyond
    /// `place_ty` are ignored.
    pub fn evaluate(&self, bits: u128) -> u128 {
        let mut ty = self.place_ty;
        if ty == Type::V128 {
            return bits;
        }
        let mut value = ty.truncate(bits as u64);
        for op in &self.ops {
            value = op.evaluate(ty, value);
            ty = op.ty;
        }
        value.into()
    }
}

/// The registers that a trampoline to a host function saves, which are all
/// that a call preserves, each with the offset of its copy from the frame
/// pointer. They are where a walk over the frames starts, and nothing on the
/// stack says which trampoline a guest used, so every one has this layout.
pub fn trampoline_saves(target: Architecture) -> Vec<(Register, i32)> {
    let slots = |numbers: Range<u8>, start: i32, register: fn(u8) -> Register| {
        numbers
            .zip((start..).step_by(8))
            .map(move |(number, offset)| (register(number), offset))
    };
    match target {
        Architecture::X86_64 => [(Register::Int(3), -48)]
            .into_iter()
            .chain(slots(12..16, -40, Register::Int))
            .collect(),
        Architecture::Aarch64(_) => slots(8..16, -144, Register::Float)
            .chain(slots(19..29, -80, Register::Int))
            .collect(),
        _ => Vec::new(),
    }
}

/// Which registers a call preserves and where a frame ends.
#[derive(Clone, Copy)]
struct Limits {
    int: u32,
    float: u32,
    frame_size: u32,
}

impl Limits {
    fn new(target: Architecture, frame_size: u32) -> Result<Self> {
        let (int, float) = match target {
            // rbx, r12 to r15
            Architecture::X86_64 => (1 << 3 | 0xf << 12, 0),
            // x19 to x28, and the low halves of v8 to v15
            Architecture::Aarch64(_) => (0x3ff << 19, 0xff << 8),
            _ => bail!("no frames can be copied on {target}"),
        };
        Ok(Limits {
            int,
            float,
            frame_size,
        })
    }

    fn register(&self, register: Register) -> Result<()> {
        let (preserved, number) = match register {
            Register::Int(number) => (self.int, number),
            Register::Float(number) => (self.float, number),
        };
        ensure!(
            number < 32 && preserved & (1 << number) != 0,
            "a call does not preserve {register:?}"
        );
        Ok(())
    }

    fn slot(&self, offset: i32, size: u32) -> Result<()> {
        ensure!(
            offset < 0 && offset.unsigned_abs() >= size && offset.unsigned_abs() <= self.frame_size,
            "{size} bytes at {offset} are not in a frame of {}",
            self.frame_size
        );
        Ok(())
    }

    fn saved(&self, saved: &[(Register, i32)]) -> Result<()> {
        for (i, (register, offset)) in saved.iter().enumerate() {
            self.register(*register)?;
            self.slot(*offset, 8)?;
            ensure!(
                saved[..i]
                    .iter()
                    .all(|(other, at)| other != register && at.abs_diff(*offset) >= 8),
                "{register:?} is saved twice, or where another register is"
            );
        }
        Ok(())
    }

    fn value(&self, value: &Value) -> Result<()> {
        match value.place {
            Place::Constant(bits) => {
                let bytes = value.place_ty.size();
                ensure!(
                    bytes >= 8 || bits >> (8 * bytes) == 0,
                    "constant {bits:#x} is no {:?}",
                    value.place_ty
                );
            }
            Place::Register(register) => {
                self.register(register)?;
                let float = matches!(register, Register::Float(_));
                // On AArch64 a call preserves only half of a vector, and on
                // x86-64 none of it.
                ensure!(
                    value.place_ty != Type::V128 && float == value.place_ty.is_float(),
                    "{register:?} holds no {:?}",
                    value.place_ty
                );
            }
            Place::Frame(offset) => self.slot(offset, value.place_ty.size())?,
        }
        let types = [value.place_ty].into_iter();
        let types = types.chain(value.ops.iter().map(|op| op.ty));
        let no_int = |ty: &Type| ty.is_float() || *ty == Type::V128;
        if let Some(ty) = types.clone().find(no_int) {
            ensure!(value.ops.is_empty(), "an operation on a {ty:?}");
        }
        ensure!(
            types.last() == Some(value.ty) && !matches!(value.ty, Type::I8 | Type::I16),
            "the value is no {:?}",
            value.ty
        );
        Ok(())
    }
}

/// The section, for reading.
#[derive(Clone, Copy)]
pub struct Table<'a> {
    target: Architecture,
    /// Per function: start, end, frame size, end of the saved registers, end
    /// of the calls.
    functions: [U32s<'a>; 5],
    /// Per saved register: which, and the offset.
    saved: [U32s<'a>; 2],
    /// Per call: the return address, and the end of the values.
    calls: [U32s<'a>; 2],
    values: &'a [u8],
}

/// What the section says about one function.
pub struct Function<'a> {
    table: Table<'a>,
    limits: Limits,
    /// Its place in the text section.
    range: Range<u32>,
    saved: Vec<(Register, i32)>,
    calls: Range<usize>,
}

/// The entry `index` of an array of ends, with the end before it as the start.
fn between(ends: U32s<'_>, index: usize) -> Range<usize> {
    let end = |i: usize| ends[i].get(LittleEndian) as usize;
    index.checked_sub(1).map_or(0, end)..end(index)
}

impl<'a> Table<'a> {
    /// Opens a section that was compiled for `target`.
    pub fn parse(section: &'a [u8], target: Architecture) -> Result<Self> {
        let mut rest = section;
        let mut array = |len: usize| -> Result<U32s<'a>> {
            let (array, tail) = object::slice_from_bytes(rest, len)
                .map_err(|()| format_err!("the suspend section is too short"))?;
            rest = tail;
            Ok(array)
        };
        let counts = array(3)?;
        let [functions, saved, calls] = [0, 1, 2].map(|i| counts[i].get(LittleEndian) as usize);
        Ok(Table {
            target,
            functions: [
                array(functions)?,
                array(functions)?,
                array(functions)?,
                array(functions)?,
                array(functions)?,
            ],
            saved: [array(saved)?, array(saved)?],
            calls: [array(calls)?, array(calls)?],
            values: rest,
        })
    }

    /// The function that a call with this return address, an offset into the
    /// text section, is in. `None` if the section has nothing about it.
    pub fn function(&self, return_address: u32) -> Result<Option<Function<'a>>> {
        let [starts, ends, frame_sizes, saved_ends, call_ends] = self.functions;
        let next = starts.partition_point(|start| start.get(LittleEndian) < return_address);
        let Some(index) = next.checked_sub(1) else {
            return Ok(None);
        };
        let range = starts[index].get(LittleEndian)..ends[index].get(LittleEndian);
        if return_address > range.end {
            return Ok(None);
        }

        let limits = Limits::new(self.target, frame_sizes[index].get(LittleEndian))?;
        let part = |ends: U32s<'_>, len: usize| {
            let range = between(ends, index);
            ensure!(
                range.start <= range.end && range.end <= len,
                "function {index} of the suspend section is damaged"
            );
            Ok(range)
        };
        let calls = part(call_ends, self.calls[0].len())?;
        let mut saved = Vec::new();
        for i in part(saved_ends, self.saved[0].len())? {
            let number = self.saved[0][i].get(LittleEndian);
            let register = match (number >> 8, number as u8) {
                (0, number) => Register::Int(number),
                (1, number) => Register::Float(number),
                _ => bail!("unknown register {number:#x}"),
            };
            saved.push((register, self.saved[1][i].get(LittleEndian) as i32));
        }
        limits.saved(&saved)?;
        Ok(Some(Function {
            table: *self,
            limits,
            range,
            saved,
            calls,
        }))
    }
}

impl<'a> Function<'a> {
    /// The number of bytes from the end of the frame to the frame pointer.
    pub fn frame_size(&self) -> u32 {
        self.limits.frame_size
    }

    /// The registers of its callers that the function saves, each with the
    /// offset of its copy from the frame pointer.
    pub fn saved(&self) -> &[(Register, i32)] {
        &self.saved
    }

    /// The values that the call with this return address, an offset into the
    /// text section, saves, in the order the guest writes them. `None` if the
    /// guest cannot be suspended at this call.
    pub fn call(
        &self,
        return_address: u32,
    ) -> Result<Option<impl Iterator<Item = Result<Value>> + use<'a>>> {
        let [addresses, ends] = self.table.calls;
        let offset = return_address
            .checked_sub(self.range.start)
            .filter(|_| return_address <= self.range.end)
            .ok_or_else(|| format_err!("{return_address:#x} is not in the function"))?;
        let addresses = &addresses[self.calls.clone()];
        let Ok(index) = addresses.binary_search_by_key(&offset, |a| a.get(LittleEndian)) else {
            return Ok(None);
        };
        let values = between(ends, self.calls.start + index);
        let mut values = self
            .table
            .values
            .get(values)
            .ok_or_else(|| format_err!("the values of {return_address:#x} are damaged"))?;
        let limits = self.limits;
        let mut failed = false;
        Ok(Some(core::iter::from_fn(move || {
            if values.is_empty() || failed {
                return None;
            }
            let value = decode(&mut values).and_then(|value| {
                limits.value(&value)?;
                Ok(value)
            });
            failed = value.is_err();
            Some(value)
        })))
    }
}

fn decode(bytes: &mut &[u8]) -> Result<Value> {
    let damaged = || format_err!("a value of the suspend section is damaged");
    let byte = |bytes: &mut &[u8]| {
        let (first, rest) = bytes.split_first()?;
        *bytes = rest;
        Some(*first)
    };
    let head = byte(bytes).ok_or_else(damaged)?;
    let (ty, count) = match (head & 3, head >> 4) {
        (0, VECTOR) => (Type::V128, 0),
        (_, VECTOR) => return Err(damaged()),
        (ty, count) => (Type::ALL[usize::from(ty)], count),
    };
    let place = match (head >> 2) & 3 {
        0 => bytes::read_uleb(bytes).map(Place::Constant),
        1 => byte(bytes).map(|n| Place::Register(Register::Int(n))),
        2 => byte(bytes).map(|n| Place::Register(Register::Float(n))),
        _ => bytes::read_sleb(bytes)
            .and_then(|offset| i32::try_from(offset).ok())
            .map(Place::Frame),
    };
    let place = place.ok_or_else(damaged)?;
    let mut place_ty = ty;
    let mut ops = Vec::new();
    let op_ty = |bytes: &mut &[u8]| Some(*Type::ALL.get(usize::from(byte(bytes)?))?);
    if count != 0 {
        place_ty = op_ty(bytes).ok_or_else(damaged)?;
    }
    for _ in 0..count {
        let kind = byte(bytes).ok_or_else(damaged)?;
        ops.push(Op {
            kind: *OpKind::ALL
                .get(usize::from(kind & 0x7f))
                .ok_or_else(|| format_err!("unknown operation {kind:#x}"))?,
            ty: op_ty(bytes).ok_or_else(damaged)?,
            constant: bytes::read_uleb(bytes).ok_or_else(damaged)?,
            constant_first: kind & 0x80 != 0,
        });
    }
    Ok(Value {
        ty,
        place,
        place_ty,
        ops,
    })
}

/// What the compiler found out about one function.
#[cfg(feature = "compile")]
pub struct FunctionBuilder {
    limits: Limits,
    len: u32,
    saved: Vec<(Register, i32)>,
    calls: Vec<(u32, usize)>,
    values: Vec<u8>,
    budget: Budget,
}

#[cfg(feature = "compile")]
impl FunctionBuilder {
    /// Starts a function of `len` bytes, with the arguments that
    /// [`Function::frame_size`] and [`Function::saved`] return.
    pub fn new(
        target: Architecture,
        len: u32,
        frame_size: u32,
        saved: Vec<(Register, i32)>,
        budget: Budget,
    ) -> Result<Self> {
        let limits = Limits::new(target, frame_size)?;
        limits.saved(&saved)?;
        Ok(FunctionBuilder {
            limits,
            len,
            saved,
            calls: Vec::new(),
            values: Vec::new(),
            budget,
        })
    }

    /// Gives back the room that nothing was added to.
    pub fn compact(&mut self) {
        self.saved.shrink_to_fit();
        self.calls.shrink_to_fit();
        self.values.shrink_to_fit();
    }

    /// Starts the call that returns to this offset in the function. Calls are
    /// added in the order of the code.
    pub fn call(&mut self, return_address: u32) -> Result<()> {
        let last = self.calls.last().map_or(0, |(address, _)| *address);
        ensure!(
            last < return_address && return_address <= self.len,
            "return address {return_address:#x} is out of order or not in the function"
        );
        self.calls.push((return_address, self.values.len()));
        Ok(())
    }

    /// Adds a value to the last call.
    pub fn value(&mut self, value: &Value) -> Result<()> {
        self.limits.value(value)?;
        let start = self.values.len();
        let kind = match value.place {
            Place::Constant(_) => 0,
            Place::Register(Register::Int(_)) => 1,
            Place::Register(Register::Float(_)) => 2,
            Place::Frame(_) => 3,
        };
        ensure!(value.ops.len() < usize::from(VECTOR), "too many operations");
        let (ty, count) = match value.ty {
            Type::V128 => (0, VECTOR),
            ty => (ty as u8, value.ops.len() as u8),
        };
        let head = ty | kind << 2 | count << 4;
        self.values.push(head);
        match value.place {
            Place::Constant(bits) => bytes::write_uleb(&mut self.values, bits),
            Place::Register(Register::Int(n) | Register::Float(n)) => self.values.push(n),
            Place::Frame(offset) => bytes::write_sleb(&mut self.values, offset.into()),
        }
        if !value.ops.is_empty() {
            self.values.push(value.place_ty as u8);
        }
        for op in &value.ops {
            let first = if op.constant_first { 0x80 } else { 0 };
            self.values.extend([op.kind as u8 | first, op.ty as u8]);
            bytes::write_uleb(&mut self.values, op.constant);
        }
        self.calls.last_mut().expect("a call was started").1 = self.values.len();
        self.budget.take(self.values.len() - start)
    }
}

/// How much space the values of one module may take. A record of two bytes can
/// take a hundred here, and the records are compressed, so a small module could
/// otherwise fill the memory of the host.
#[cfg(feature = "compile")]
#[derive(Clone, Default)]
pub struct Budget {
    limit: usize,
    used: Arc<AtomicUsize>,
}

#[cfg(feature = "compile")]
impl Budget {
    /// For a module of `size` bytes. The shipped guests need up to twice their
    /// size.
    pub fn new(size: usize) -> Self {
        Budget {
            limit: size.saturating_mul(8).saturating_add(16 << 20),
            used: Default::default(),
        }
    }

    fn take(&self, size: usize) -> Result<()> {
        let before = self.used.fetch_add(size, Ordering::Relaxed);
        ensure!(
            before + size <= self.limit,
            "what the calls of the module save takes more than {} bytes",
            self.limit
        );
        Ok(())
    }
}

/// The section, for writing.
#[cfg(feature = "compile")]
#[derive(Default)]
pub struct TableBuilder {
    functions: [Vec<u32>; 5],
    saved: [Vec<u32>; 2],
    calls: [Vec<u32>; 2],
    /// The values of each function, and how many bytes they are.
    values: Vec<Box<[u8]>>,
    values_len: usize,
}

#[cfg(feature = "compile")]
impl TableBuilder {
    /// Adds a function at `range` of the text section, after those before it.
    pub fn push(&mut self, range: Range<u32>, function: FunctionBuilder) -> Result<()> {
        assert_eq!(range.end - range.start, function.len);
        assert!(
            self.functions[1]
                .last()
                .is_none_or(|end| *end <= range.start)
        );

        let base = self.values_len;
        self.values_len += function.values.len();
        self.values.push(function.values.into_boxed_slice());
        ensure!(
            u32::try_from(self.values_len).is_ok(),
            "the values that suspended calls save take more than 4 GiB"
        );
        for (address, end) in &function.calls {
            self.calls[0].push(*address);
            self.calls[1].push((base + end) as u32);
        }
        for (register, offset) in &function.saved {
            self.saved[0].push(match register {
                Register::Int(number) => u32::from(*number),
                Register::Float(number) => 1 << 8 | u32::from(*number),
            });
            self.saved[1].push(*offset as u32);
        }
        let entry = [
            range.start,
            range.end,
            function.limits.frame_size,
            self.saved[0].len() as u32,
            self.calls[0].len() as u32,
        ];
        for (array, value) in self.functions.iter_mut().zip(entry) {
            array.push(value);
        }
        Ok(())
    }

    /// Hands the section to `write`, piece by piece.
    pub fn serialize(&self, mut write: impl FnMut(&[u8])) {
        let counts = [&self.functions[0], &self.saved[0], &self.calls[0]];
        let counts = counts.map(|array| array.len() as u32).to_vec();
        let arrays = self.functions.iter().chain(&self.saved).chain(&self.calls);
        for array in [&counts].into_iter().chain(arrays) {
            let array: Vec<_> = array.iter().map(|x| U32::new(LittleEndian, *x)).collect();
            write(object::bytes_of_slice(&array));
        }
        for values in &self.values {
            write(values);
        }
    }
}

#[cfg(all(test, feature = "compile"))]
mod tests {
    use super::*;
    use alloc::vec;

    const X86: Architecture = Architecture::X86_64;
    const ARM: Architecture = Architecture::Aarch64(target_lexicon::Aarch64Architecture::Aarch64);

    fn constant(bits: u64, ty: Type) -> Value {
        Value {
            ty,
            place: Place::Constant(bits),
            place_ty: ty,
            ops: Vec::new(),
        }
    }

    fn at(place: Place, ty: Type) -> Value {
        Value {
            place,
            ..constant(0, ty)
        }
    }

    /// Two functions, the first with two calls and the second with one.
    fn functions(target: Architecture) -> [(Range<u32>, FunctionBuilder, Vec<Vec<Value>>); 2] {
        let float = target != X86;
        let mut saved = vec![(Register::Int(12), -8), (Register::Int(3), -16)];
        let mut register = Register::Int(3);
        if float {
            saved = vec![(Register::Int(19), -8), (Register::Float(8), -16)];
            register = Register::Float(15);
        }
        let ty = if float { Type::F64 } else { Type::I64 };
        let ops = [
            (OpKind::Uextend, Type::I64, 0, false),
            (OpKind::Isub, Type::I64, u64::MAX, true),
            (OpKind::Ireduce, Type::I32, 0, false),
        ];
        let computed = Value {
            ty: Type::I32,
            place: Place::Frame(-1),
            place_ty: Type::I8,
            ops: ops
                .map(|(kind, ty, constant, constant_first)| Op {
                    kind,
                    ty,
                    constant,
                    constant_first,
                })
                .to_vec(),
        };
        let calls = [
            vec![
                vec![
                    constant(0xffff_ffff, Type::I32),
                    at(Place::Register(register), ty),
                    computed,
                ],
                vec![],
            ],
            vec![vec![
                constant(1 << 63, Type::F64),
                at(Place::Frame(-32), Type::F32),
                at(Place::Frame(-32), Type::V128),
                at(Place::Frame(-17), Type::V128),
                constant(0, Type::V128),
                constant(7, Type::I32),
            ]],
        ];
        let [first, second] = calls;
        let build = |range: Range<u32>, saved, calls: Vec<Vec<Value>>| {
            let len = range.end - range.start;
            let mut function =
                FunctionBuilder::new(target, len, 32, saved, Budget::new(0)).unwrap();
            for (i, values) in calls.iter().enumerate() {
                // The last call returns to the end of the function.
                let left = (calls.len() - 1 - i) as u32;
                function.call(len - 4 * left).unwrap();
                for value in values {
                    function.value(value).unwrap();
                }
            }
            (range, function, calls)
        };
        [
            build(16..32, saved, first),
            build(32..40, Vec::new(), second),
        ]
    }

    fn section(target: Architecture) -> Vec<u8> {
        let functions = functions(target);
        let mut table = TableBuilder::default();
        for (range, function, _) in functions {
            table.push(range, function).unwrap();
        }
        let mut section = Vec::new();
        table.serialize(|bytes| section.extend_from_slice(bytes));
        section
    }

    #[test]
    fn round_trip() {
        for target in [X86, ARM] {
            let section = section(target);
            let table = Table::parse(&section, target).unwrap();
            for (range, builder, calls) in functions(target) {
                let mut found = Vec::new();
                for address in range.start + 1..=range.end {
                    let function = table.function(address).unwrap().unwrap();
                    assert_eq!(function.frame_size(), 32);
                    assert_eq!(function.saved(), builder.saved);
                    if let Some(values) = function.call(address).unwrap() {
                        found.push(values.collect::<Result<Vec<_>>>().unwrap());
                    }
                }
                assert_eq!(found, calls);
            }
            for address in [0, 16, 41, u32::MAX] {
                assert!(table.function(address).unwrap().is_none());
            }
            let function = table.function(20).unwrap().unwrap();
            assert!(function.call(16 - 1).is_err());
            assert!(function.call(33).is_err());
        }
    }

    /// Reads all there is.
    fn read(section: &[u8]) -> Result<()> {
        let table = Table::parse(section, X86)?;
        for address in 0..64 {
            let Some(function) = table.function(address)? else {
                continue;
            };
            if let Some(values) = function.call(address)? {
                for value in values {
                    value?;
                }
            }
        }
        Ok(())
    }

    #[test]
    fn a_damaged_section_does_not_panic() {
        let section = section(X86);
        read(&section).unwrap();
        for len in 0..section.len() {
            assert!(read(&section[..len]).is_err(), "{len} bytes");
        }
        for i in 0..section.len() {
            for bits in [1, 0x10, 0x80, 0xff] {
                let mut damaged = section.clone();
                damaged[i] ^= bits;
                let _ = read(&damaged);
            }
        }
    }

    #[test]
    fn a_location_is_checked_again() {
        let read_with = |saved, value| {
            let mut function = FunctionBuilder::new(X86, 16, 32, saved, Budget::new(0)).unwrap();
            function.call(8).unwrap();
            function.value(&at(value, Type::I32)).unwrap();
            // The section says that the frame is smaller.
            function.limits.frame_size = 16;
            let mut table = TableBuilder::default();
            table.push(0..16, function).unwrap();
            let mut section = Vec::new();
            table.serialize(|bytes| section.extend_from_slice(bytes));
            read(&section)
        };
        read_with(vec![(Register::Int(3), -16)], Place::Frame(-16)).unwrap();
        let far = "are not in a frame of 16";
        refused(read_with(Vec::new(), Place::Frame(-20)), far);
        refused(
            read_with(vec![(Register::Int(3), -24)], Place::Constant(0)),
            far,
        );
    }

    #[track_caller]
    fn refused<T>(result: Result<T>, reason: &str) {
        let error = result.err().expect("accepted").to_string();
        assert!(error.contains(reason), "`{reason}` is not in: {error}");
    }

    #[test]
    fn frames_are_checked() {
        let new = |target, saved: &[_]| {
            FunctionBuilder::new(target, 16, 32, saved.to_vec(), Budget::new(0))
        };
        for number in 0..=255 {
            let preserved = |target, register| new(target, &[(register, -8)]).is_ok();
            let int = Register::Int(number);
            let float = Register::Float(number);
            assert_eq!(preserved(X86, int), matches!(number, 3 | 12..=15));
            assert!(!preserved(X86, float));
            assert_eq!(preserved(ARM, int), matches!(number, 19..=28));
            assert_eq!(preserved(ARM, float), matches!(number, 8..=15));
        }
        let register = Register::Int(12);
        for offset in [0, 8, -7, -33, i32::MIN, i32::MAX] {
            refused(new(X86, &[(register, offset)]), "are not in a frame of 32");
        }
        new(X86, &[(register, -32)]).unwrap();
        refused(
            new(X86, &[(register, -8), (register, -16)]),
            "is saved twice",
        );
        for offset in [-8, -9, -15] {
            let saved = [(register, -8), (Register::Int(3), offset)];
            refused(new(X86, &saved), "where another register is");
            let saved = [(Register::Int(3), offset), (register, -8)];
            refused(new(X86, &saved), "where another register is");
        }
        refused(
            new(Architecture::S390x, &[]),
            "no frames can be copied on s390x",
        );
    }

    #[test]
    fn a_vector_is_all_of_its_bits() {
        let bits = 0x0123_4567_89ab_cdef_0011_2233_4455_6677;
        let value = |ty| at(Place::Frame(-32), ty).evaluate(bits);
        assert_eq!(value(Type::V128), bits);
        assert_eq!(value(Type::F64), 0x0011_2233_4455_6677);
        assert_eq!(value(Type::F32), 0x4455_6677);
    }

    #[test]
    fn values_are_checked() {
        let mut function = FunctionBuilder::new(X86, 16, 32, Vec::new(), Budget::new(0)).unwrap();
        refused(function.call(0), "out of order");
        refused(function.call(17), "not in the function");
        function.call(8).unwrap();
        refused(function.call(8), "out of order");

        let mut check = |value: Value, reason: &str| refused(function.value(&value), reason);
        check(constant(1 << 32, Type::I32), "is no I32");
        check(at(Place::Frame(-4), Type::I64), "are not in a frame");
        check(at(Place::Frame(-36), Type::I32), "are not in a frame");
        check(
            at(Place::Register(Register::Int(0)), Type::I32),
            "does not preserve",
        );
        check(
            at(Place::Register(Register::Int(3)), Type::F64),
            "holds no F64",
        );
        check(constant(1, Type::I8), "the value is no I8");
        let mut value = constant(1, Type::I64);
        value.ty = Type::I32;
        check(value, "the value is no I32");
        let op = Op {
            kind: OpKind::Bnot,
            ty: Type::I32,
            constant: 0,
            constant_first: false,
        };
        let mut value = constant(1, Type::F32);
        value.ty = Type::I32;
        value.ops = vec![op];
        check(value, "an operation on a F32");
        for count in [15, 16] {
            let mut value = constant(1, Type::I32);
            value.ops = vec![op; count];
            check(value, "too many operations");
        }

        check(at(Place::Frame(-15), Type::V128), "are not in a frame");
        check(at(Place::Frame(-33), Type::V128), "are not in a frame");
        let mut value = constant(1, Type::V128);
        value.ty = Type::I32;
        value.ops = vec![op];
        check(value, "an operation on a V128");
        let mut value = constant(1, Type::I32);
        value.ty = Type::V128;
        value.ops = vec![Op {
            ty: Type::V128,
            ..op
        }];
        check(value, "an operation on a V128");
        // A call preserves half of it.
        let mut function = FunctionBuilder::new(ARM, 16, 32, Vec::new(), Budget::new(0)).unwrap();
        function.call(8).unwrap();
        for register in [Register::Float(8), Register::Int(19)] {
            let value = at(Place::Register(register), Type::V128);
            refused(function.value(&value), "holds no V128");
        }
    }
}
