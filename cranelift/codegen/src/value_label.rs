use crate::HashMap;
use crate::ir::ValueLabel;
use crate::machinst::Reg;
use alloc::vec::Vec;

#[cfg(feature = "enable-serde")]
use serde_derive::{Deserialize, Serialize};

/// Value location range.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "enable-serde", derive(Serialize, Deserialize))]
pub struct ValueLocRange {
    /// The ValueLoc containing a ValueLabel during this range.
    pub loc: LabelValueLoc,
    /// The start of the range. It is an offset in the generated code.
    pub start: u32,
    /// The end of the range. It is an offset in the generated code.
    pub end: u32,
}

/// The particular location for a value.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "enable-serde", derive(Serialize, Deserialize))]
pub enum LabelValueLoc {
    /// Register.
    Reg(Reg),
    /// Offset from the Canonical Frame Address (aka CFA).
    CFAOffset(i64),
}

/// Where a value requested at a call is while the callee runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "enable-serde", derive(Serialize, Deserialize))]
pub enum CallValue {
    /// In a register the callee preserves: its class (0 integer, 1 float,
    /// 2 vector) and hardware encoding.
    Register {
        /// The register's class.
        class: u8,
        /// The register's hardware encoding.
        hw_enc: u8,
    },
    /// In the frame of the function that makes the call, at this offset
    /// in bytes from the value its frame pointer register has while its
    /// body runs. On x86-64 that is `rbp`, which a callee that sets up a
    /// frame saves at the address its own `rbp` then holds. The offset
    /// is negative: the slot is below the saved frame pointer.
    Frame(i64),
    /// Locations are only reported for x86-64 and for a function that
    /// sets up a frame pointer; this is another target or frame.
    Unverified,
    /// The register allocator in use does not say precisely where values
    /// are.
    Allocator,
    /// A constant with these bits, which may be in no register. The bits
    /// of a type narrower than 64 bits are zero-extended.
    Const(u64),
    /// The optimizer does not compute the value before the call.
    NotComputed,
    /// Lowering gave the value no register of its own.
    NoRegister,
    /// No register or stack slot holds the value across the call.
    NotLive,
    /// Only a register that the call clobbers holds the value. The
    /// register allocator does not keep a live value there, so this is
    /// a defence that no test produces.
    Clobbered,
}

/// The answer to one [`crate::ir::DataFlowGraph::request_call_values`].
#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(feature = "enable-serde", derive(Serialize, Deserialize))]
pub struct CallValues {
    /// The tag of the request.
    pub tag: u32,
    /// The return address of the call, as an offset in the function.
    pub ret_addr: u32,
    /// One entry per requested value, in the order of the request.
    pub values: alloc::vec::Vec<CallValue>,
}

/// Resulting map of Value labels and their ranges/locations.
pub type ValueLabelsRanges = HashMap<ValueLabel, Vec<ValueLocRange>>;
