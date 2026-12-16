//! Where the values an embedder names are held at chosen calls.
//!
//! The embedder says, for a call in a function, which locals it is
//! interested in. Compilation answers with the return address of that call
//! and, for each local, where its value is while the callee runs. Asking
//! changes nothing in the code that is emitted, so a value the compiler
//! would not have kept is reported as missing, with the reason.

use crate::prelude::*;
use std::collections::BTreeMap;
use std::sync::Mutex;

/// The type of a local the embedder asks for.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug)]
pub enum SavedType {
    /// `i32`
    I32,
    /// `i64`
    I64,
    /// `f32`
    F32,
    /// `f64`
    F64,
}

/// One value the embedder lists for a call, in its own order.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum SavedValue {
    /// A constant the embedder already knows. It has no location.
    Const,
    /// The local with this index, which the embedder believes has this type.
    Local {
        /// Index of the local in its function.
        index: u32,
        /// The type the embedder expects.
        ty: SavedType,
    },
}

/// The calls asked about: function index, then the ordinal of the call
/// among the `call` and `call_indirect` operators of that function's body,
/// then the values in order.
pub type CallSiteRequests = BTreeMap<u32, BTreeMap<u32, Vec<SavedValue>>>;

/// Why nothing is reported for any call of a function.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug)]
pub enum FunctionDeclined {
    /// One of the calls asked about is a `call_indirect`.
    IndirectCall,
    /// Inlining is enabled, and calls are not followed through it.
    Inlining,
    /// The index names no function that this compilation translated.
    NotCompiled,
}

/// Why no values are reported for a call.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug)]
pub enum SiteDeclined {
    /// The function has no local with this index.
    NoSuchLocal(u32),
    /// The local with this index does not have the type asked for.
    TypeMismatch(u32),
    /// The local with this index is a vector or a reference, which cannot
    /// be asked for.
    UnsupportedType(u32),
    /// The function has fewer calls than the ordinal.
    NoSuchCall,
    /// The call cannot be reached, so no code was translated for it.
    Unreachable,
    /// No single machine call was emitted for the call, for example
    /// because the optimizer removed the branch it is in.
    NotEmitted,
}

/// Where a value is while the callee runs.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug)]
pub enum Place {
    /// In the frame of the function that makes the call, at this offset
    /// in bytes from the value its frame pointer register has while its
    /// body runs. On x86-64 that is `rbp`: a callee that sets up a frame
    /// saves it at the address its own `rbp` then holds, and Wasmtime's
    /// frames always do. The offset is negative.
    Stack(i64),
    /// In a register the callee preserves: its class (0 integer, 1 float,
    /// 2 vector) and hardware encoding.
    Register(u8, u8),
    /// Not stored: the compiler knows the value, and these are its bits,
    /// zero-extended to 64: an `i32` or an `f32` is in the low 32 bits and
    /// the high 32 are zero.
    Known(u64),
}

/// Why a local has no place at a call.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug)]
pub enum Missing {
    /// Control flow joins before the call and naming the value would add a
    /// block parameter.
    Join,
    /// The optimizer does not compute the value on the path to the call.
    NotComputed,
    /// The value is not held in one register. No local of a type that
    /// can be asked for is like that, so this is not expected.
    NoRegister,
    /// The value is not live across the call.
    NotLive,
    /// The value is in a register the call overwrites. The register
    /// allocator does not keep a live value there, so this is not
    /// expected: the check is a defence and no test produces it.
    Clobbered,
    /// Locations are only reported for x86-64 and for a function that
    /// sets up a frame pointer; this is another target or frame.
    Unverified,
    /// The register allocator in use does not say precisely where values
    /// are.
    Allocator,
}

/// The answer for one listed value.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Saved {
    /// The embedder's constant.
    Const,
    /// A local, with the type the module gives it.
    Local {
        /// Index of the local.
        index: u32,
        /// Type of the local in the module.
        ty: SavedType,
        /// Where its value at the call is, or why that is not known.
        place: Result<Place, Missing>,
    },
}

/// The answer for one call.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct CallSite {
    /// Offset of the call's return address from the start of its function,
    /// when one machine call was emitted for it. It is there even when the
    /// values are refused for naming a local or type the function lacks.
    pub return_address: Option<u32>,
    /// The values in the order asked.
    pub values: Result<Vec<Saved>, SiteDeclined>,
}

/// The answer for one function.
#[derive(Clone, PartialEq, Eq, Debug, Default)]
pub struct FunctionCallSites {
    /// Set when the function is declined whole; `sites` is then empty.
    pub declined: Option<FunctionDeclined>,
    /// The calls asked about, by ordinal.
    pub sites: BTreeMap<u32, CallSite>,
}

/// The answers of a compilation, by function index.
pub type CallSiteAnswers = BTreeMap<u32, FunctionCallSites>;

/// Requests going into a compilation and the answers coming out of it.
#[derive(Debug, Default)]
pub struct CallSites {
    /// What the embedder asks.
    pub requests: CallSiteRequests,
    /// Filled in as functions are compiled.
    pub answers: Mutex<CallSiteAnswers>,
}
