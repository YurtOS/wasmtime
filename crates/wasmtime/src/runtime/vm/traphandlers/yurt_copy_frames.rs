//! `Caller::yurt_copy_frames`.
//!
//! The compiler says where each call that can suspend the guest finds what
//! Asyncify would save there: `wasmtime_environ::yurt_suspend`. A value can be
//! in a register that a function further in has saved, so the walk goes from
//! the innermost frame outwards and keeps the registers as they were in each.

use super::tls;
use crate::prelude::*;
use crate::runtime::store::StoreOpaque;
use core::fmt;
use target_lexicon::Architecture;
use wasmtime_environ::yurt_suspend::{Place, Register, Table, trampoline_saves};
use wasmtime_unwinder::Frame;

/// Why [`Caller::yurt_copy_frames`](crate::Caller::yurt_copy_frames) refused.
/// Functions are named by their index in their module.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum CopyRefusal {
    /// The bytes are more than the limit.
    TooLarge,
    /// A function on the stack is in a call that cannot be suspended.
    #[expect(missing_docs, reason = "self-describing field")]
    UnrecordedCall { function: u32 },
    /// A function on the stack never suspends, or its module is not Asyncified.
    #[expect(missing_docs, reason = "self-describing field")]
    NoRecords { function: u32 },
    /// A module's start function is running, and nothing can enter it again.
    StartFunction,
    /// The guest was entered from a host function that a guest called.
    NestedEntry,
    /// The stack has an activation of another store.
    OtherStore,
    /// The guest was entered on another thread too, or only there: a host
    /// function gave its `Caller` to that thread. An entry on a fiber that is
    /// suspended or was leaked counts too.
    OtherThread,
    /// The host called the host function itself.
    NoGuest,
}

impl fmt::Display for CopyRefusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            CopyRefusal::TooLarge => write!(f, "the frames take more bytes than allowed"),
            CopyRefusal::UnrecordedCall { function } => {
                write!(
                    f,
                    "function {function} is in a call that cannot be suspended"
                )
            }
            CopyRefusal::NoRecords { function } => {
                write!(f, "function {function} cannot be suspended")
            }
            CopyRefusal::StartFunction => write!(f, "a module's start function is running"),
            CopyRefusal::NestedEntry => {
                write!(
                    f,
                    "the guest was entered from a host function that a guest called"
                )
            }
            CopyRefusal::OtherStore => write!(f, "another store is active on this stack"),
            CopyRefusal::OtherThread => write!(f, "the guest was also entered elsewhere"),
            CopyRefusal::NoGuest => write!(f, "no guest is running"),
        }
    }
}

impl core::error::Error for CopyRefusal {}

/// The registers that calls preserve, by number.
struct Registers {
    int: [u64; 32],
    float: [u64; 32],
}

impl Registers {
    fn slot(&mut self, register: Register) -> &mut u64 {
        match register {
            Register::Int(number) => &mut self.int[usize::from(number)],
            Register::Float(number) => &mut self.float[usize::from(number)],
        }
    }
}

/// The memory of a frame: from the end of the frame that it called, whose
/// frame pointer is `callee`, to its own frame pointer.
struct Slots {
    callee: usize,
    fp: usize,
}

impl Slots {
    /// Reads `size` bytes, at most 16.
    ///
    /// # Safety
    ///
    /// Both must be the frame pointers of neighboring frames on the stack.
    unsafe fn read(&self, offset: i32, size: u32) -> u128 {
        let start = self.fp.wrapping_add_signed(offset as isize);
        // The callee's frame pointer points to its saved frame pointer and
        // return address.
        let end = self.callee + 2 * size_of::<usize>();
        assert!(
            start >= end && start < self.fp && size as usize <= self.fp - start,
            "{size} bytes at {offset} are not in the frame"
        );
        let mut bytes = [0; 16];
        // Safety: the bytes are in a frame on the stack, all of which is
        // mapped. The guest is not running, so nobody writes them.
        unsafe {
            core::ptr::copy_nonoverlapping(start as *const u8, bytes.as_mut_ptr(), size as usize);
        }
        u128::from_le_bytes(bytes)
    }
}

pub(crate) fn yurt_copy_frames(store: &StoreOpaque, limit: usize) -> Result<Vec<u8>, CopyRefusal> {
    // Without it the trampoline has not saved the registers.
    assert!(
        store.engine().tunables().yurt_copy_frames,
        "`Config::yurt_copy_frames` is not enabled"
    );
    let context = store.vm_store_context();
    // Safety: only this thread uses the store.
    let trampoline = unsafe { *context.last_wasm_exit_trampoline_fp.get() };
    let entries = unsafe { *context.yurt_entries.get() };
    tls::with(|state| {
        // A host function that Wasm or the host called runs in an activation.
        // Only its own thread can see that and the ones further out.
        let innermost = state.ok_or(CopyRefusal::OtherThread)?;
        let mut here = 0;
        for state in innermost.iter() {
            here += 1;
            if !core::ptr::eq(context, state.vm_store_context.get().as_ptr()) {
                return Err(CopyRefusal::OtherStore);
            }
            // Safety: the state of an activation on the stack.
            if unsafe { state.old_last_wasm_exit_pc() } != 0 {
                return Err(CopyRefusal::NestedEntry);
            }
        }
        // The store knows of the activations on all threads.
        if here != entries {
            return Err(CopyRefusal::OtherThread);
        }
        Ok(())
    })?;

    // Safety: only this thread uses the store, and the guest is not running.
    let (pc, fp, entry) = unsafe {
        (
            *context.last_wasm_exit_pc.get(),
            context.last_wasm_exit_fp(),
            *context.last_wasm_entry_fp.get(),
        )
    };
    if pc == 0 {
        return Err(CopyRefusal::NoGuest);
    }

    let target = Architecture::host();
    let mut registers = Registers {
        int: [0; 32],
        float: [0; 32],
    };
    for (register, offset) in trampoline_saves(target) {
        let copy = trampoline.wrapping_add_signed(offset as isize) as *const u64;
        // Safety: a `Caller` exists only in a host function, and Wasm calls
        // those through such a trampoline, whose frame is still there. The
        // compiler has checked the layout.
        *registers.slot(register) = unsafe { copy.read() };
    }

    let mut bytes = Vec::new();
    let mut callee = trampoline;
    let mut outermost = None;
    // Safety: these describe the innermost activation, which is on the stack.
    let frames = unsafe { wasmtime_unwinder::frame_iterator(store.unwinder(), pc, fp, entry) };
    for frame in frames {
        // Safety: frames that follow each other.
        unsafe { copy_frame(store, &frame, callee, &mut registers, limit, &mut bytes)? };
        callee = frame.fp();
        outermost = Some(frame.pc());
    }

    // The host entered the outermost function, or one that made a tail call and
    // has no frame. That one would run from its start in a rewind.
    let unwinder = store.unwinder();
    // Safety: the frame that the entry trampoline called, or if there is none
    // the trampoline to the host.
    let entry = outermost.map_or(pc, |_| unsafe {
        unwinder.get_next_older_pc_from_fp(callee)
    });
    if let Some(index) = store.modules().yurt_hidden_entry(entry, outermost) {
        let function = index.as_u32();
        return Err(CopyRefusal::NoRecords { function });
    }
    Ok(bytes)
}

/// Appends what `frame` saves, and gives `registers` the values that they have
/// in its caller.
///
/// # Safety
///
/// `frame` must be the frame of a Wasm function on the stack that has called
/// the function with the frame pointer `callee`.
unsafe fn copy_frame(
    store: &StoreOpaque,
    frame: &Frame,
    callee: usize,
    registers: &mut Registers,
    limit: usize,
    bytes: &mut Vec<u8>,
) -> Result<(), CopyRefusal> {
    const DAMAGED: &str = "the suspend section of a compiled module is damaged";
    let (index, section, return_address) = store
        .modules()
        .yurt_suspended_function(frame.pc())
        .expect("a frame between two trampolines is one of a Wasm function");
    let index = index.ok_or(CopyRefusal::StartFunction)?.as_u32();
    let table = Table::parse(section, Architecture::host()).expect(DAMAGED);
    let function = table.function(return_address).expect(DAMAGED);
    let function = function.ok_or(CopyRefusal::NoRecords { function: index })?;
    let values = function.call(return_address).expect(DAMAGED);
    let values = values.ok_or(CopyRefusal::UnrecordedCall { function: index })?;
    let saved = function.saved().iter().copied();
    #[cfg(all(
        test,
        unix,
        feature = "cranelift",
        any(target_arch = "x86_64", target_arch = "aarch64")
    ))]
    let (values, saved) = tests::seed_defect(values, saved);

    let slots = Slots {
        callee,
        fp: frame.fp(),
    };
    for value in values {
        let value = value.expect(DAMAGED);
        let place = match value.place {
            Place::Constant(bits) => bits.into(),
            Place::Register(register) => (*registers.slot(register)).into(),
            // Safety: as this function requires.
            Place::Frame(offset) => unsafe { slots.read(offset, value.place_ty.size()) },
        };
        let size = value.ty.size() as usize;
        if size > limit - bytes.len() {
            return Err(CopyRefusal::TooLarge);
        }
        bytes.extend_from_slice(&value.evaluate(place).to_le_bytes()[..size]);
    }
    for (register, offset) in saved {
        // Safety: as this function requires.
        *registers.slot(register) = unsafe { slots.read(offset, 8) as u64 };
    }
    Ok(())
}

#[cfg(all(
    test,
    unix,
    feature = "cranelift",
    any(target_arch = "x86_64", target_arch = "aarch64")
))]
mod tests;
