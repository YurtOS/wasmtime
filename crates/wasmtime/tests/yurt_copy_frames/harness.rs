//! A guest that can be suspended, by unwinding it and by copying its frames.
//! The unit tests of `yurt_copy_frames` in the library use this too.

use super::*;
use std::{mem, ops::Range};

pub const GUEST: &str = include_str!("guest.wat");

/// The guest, but `direct` makes its call with an exception handler.
pub fn with_handler() -> String {
    GUEST.replacen(
        "call $leaf\n",
        "try_table (type $step) (catch_all 0) call $leaf end\n",
        1,
    )
}

pub fn config(copy_frames: bool) -> Config {
    let mut config = Config::new();
    config.compiler_inlining(Inlining::No);
    config.yurt_copy_frames(copy_frames);
    config
}

/// The engine that can copy frames, and one that runs the module as it is.
pub fn engines() -> [Engine; 2] {
    [true, false].map(|on| Engine::new(&config(on)).unwrap())
}

/// Where the guest keeps what it saves.
pub const DATA: i32 = 1024;

#[derive(Default)]
pub struct State {
    /// The instances that suspend together.
    pub guests: Vec<Instance>,
    /// How many calls of `pause` return before one suspends the guest.
    pub pauses: Option<u32>,
    pub rewinding: bool,
    /// How many bytes to copy at most. `None` makes the guest unwind.
    pub limit: Option<usize>,
    pub copied: Option<Result<Vec<u8>, CopyRefusal>>,
}

pub struct Guest {
    pub store: Store<State>,
}

/// The memories of a suspended guest.
pub struct Suspended(pub Vec<Vec<u8>>);

impl Suspended {
    /// The bytes that its frames saved. The second instance has the innermost.
    pub fn frames(&self) -> Vec<u8> {
        let frames = self.0.iter().rev().map(|memory| &memory[saved(memory)]);
        frames.collect::<Vec<_>>().concat()
    }

    /// The same guest with other bytes, as many as before.
    pub fn with_frames(&self, mut bytes: &[u8]) -> Self {
        let mut memories = self.0.clone();
        for memory in memories.iter_mut().rev() {
            let range = saved(memory);
            let (frames, rest) = bytes.split_at(range.len());
            memory[range].copy_from_slice(frames);
            bytes = rest;
        }
        assert!(bytes.is_empty());
        Suspended(memories)
    }
}

/// Where in the memory the frames are.
fn saved(memory: &[u8]) -> Range<usize> {
    let data = DATA as usize;
    let cursor = memory[data..].first_chunk().unwrap();
    data + 8..u32::from_le_bytes(*cursor) as usize
}

pub fn pause(mut caller: Caller<'_, State>, x: i32) -> Result<i32> {
    let guests = caller.data().guests.clone();
    if mem::take(&mut caller.data_mut().rewinding) {
        for guest in &guests {
            control(&mut caller, *guest, "asyncify_stop_rewind", None)?;
        }
    }
    let state = caller.data_mut();
    if let Some(pauses @ 1..) = &mut state.pauses {
        *pauses -= 1;
    } else if state.pauses == Some(0) {
        if let Some(limit) = state.limit {
            let copied = caller.yurt_copy_frames(limit);
            caller.data_mut().copied = Some(copied);
            bail!("suspended");
        }
        for guest in guests {
            control(&mut caller, guest, "asyncify_start_unwind", Some(DATA))?;
        }
    }
    Ok(x)
}

pub fn control(
    mut store: impl AsContextMut,
    guest: Instance,
    name: &str,
    data: Option<i32>,
) -> Result<()> {
    let function = guest.get_func(&mut store, name).unwrap();
    let data: Vec<_> = data.into_iter().map(Val::I32).collect();
    function.call(store, &data, &mut [])
}

impl Guest {
    /// The first of two instances calls `leaf` of the second as its `next`.
    pub fn new(module: &Module) -> Self {
        let mut store = Store::new(module.engine(), State::default());
        store.set_epoch_deadline(1);
        let pause = Func::wrap(&mut store, pause);
        let none = Func::wrap(&mut store, |_: i32| -> Result<i32> { bail!("no next") });
        let second = Instance::new(&mut store, module, &[pause.into(), none.into()]).unwrap();
        let next = second.get_func(&mut store, "leaf").unwrap();
        let first = Instance::new(&mut store, module, &[pause.into(), next.into()]).unwrap();
        let mut guest = Guest { store };
        for instance in [first, second] {
            guest.store.data_mut().guests.push(instance);
            let memory = guest.memory(instance);
            let area = [DATA + 8, DATA + 1024].map(i32::to_le_bytes).concat();
            memory
                .write(&mut guest.store, DATA as usize, &area)
                .unwrap();
        }
        guest
    }

    pub fn memory(&mut self, instance: Instance) -> Memory {
        instance.get_memory(&mut self.store, "memory").unwrap()
    }

    pub fn call(&mut self, name: &str, x: i32) -> Result<i32> {
        let guest = self.store.data().guests[0];
        let function = guest.get_typed_func::<i32, i32>(&mut self.store, name)?;
        function.call(&mut self.store, x)
    }

    /// Copies the frames, at most `limit` bytes, at the `pauses`th pause of a
    /// call, which must get that far.
    pub fn copy(
        &mut self,
        name: &str,
        x: i32,
        pauses: u32,
        limit: usize,
    ) -> Result<Vec<u8>, CopyRefusal> {
        let state = self.store.data_mut();
        (state.pauses, state.limit) = (Some(pauses), Some(limit));
        let error = self.call(name, x).unwrap_err();
        let state = self.store.data_mut();
        (state.pauses, state.limit) = (None, None);
        let copied = state.copied.take();
        copied.unwrap_or_else(|| panic!("the guest was not suspended: {error:?}"))
    }

    /// Unwinds at the `pauses`th pause of a call, which must get that far.
    pub fn suspend(&mut self, name: &str, x: i32, pauses: u32) -> Suspended {
        self.store.data_mut().pauses = Some(pauses);
        self.call(name, x).unwrap();
        assert_eq!(self.store.data().pauses, Some(0));
        let guests = self.store.data().guests.clone();
        let memories = guests.into_iter().map(|guest| {
            control(&mut self.store, guest, "asyncify_stop_unwind", None).unwrap();
            self.memory(guest).data(&self.store).to_vec()
        });
        let suspended = Suspended(memories.collect());
        self.store.data_mut().pauses = None;
        suspended
    }

    /// Continues what another guest was doing.
    pub fn resume(&mut self, name: &str, suspended: &Suspended) -> Result<i32> {
        self.start_rewind(suspended);
        // Any argument will do: the function restores its own.
        let result = self.call(name, -1)?;
        assert!(!self.store.data().rewinding);
        // Every frame of the continuation was read.
        for guest in self.store.data().guests.clone() {
            let memory = self.memory(guest);
            let mut cursor = [0; 4];
            memory.read(&self.store, DATA as usize, &mut cursor)?;
            assert_eq!(i32::from_le_bytes(cursor), DATA + 8);
        }
        Ok(result)
    }

    pub fn start_rewind(&mut self, suspended: &Suspended) {
        let guests = self.store.data().guests.clone();
        for (guest, bytes) in guests.into_iter().zip(&suspended.0) {
            let memory = self.memory(guest);
            memory.write(&mut self.store, 0, bytes).unwrap();
            control(&mut self.store, guest, "asyncify_start_rewind", Some(DATA)).unwrap();
            let state = guest.get_typed_func::<(), i32>(&mut self.store, "asyncify_get_state");
            assert_eq!(state.unwrap().call(&mut self.store, ()).unwrap(), 2);
        }
        self.store.data_mut().rewinding = true;
    }
}

pub fn modules() -> [Module; 2] {
    modules_of(GUEST)
}

pub fn modules_of(wat: &str) -> [Module; 2] {
    engines().map(|engine| Module::new(&engine, wat).unwrap())
}

/// The calls of the guest that are compared, each with the pauses it has and
/// where its frames, innermost first, save what nothing reads.
pub const CALLS: [(&str, u32, &[&[usize]]); 5] = [
    ("leaf", 1, &[&[24]]),
    ("direct", 1, &[&[24, 28 + 8]]),
    ("indirect", 1, &[&[24, 28 + 8]]),
    ("imported", 1, &[&[24]]),
    (
        "run",
        3,
        &[
            &[24, 28 + 8, 28 + 12 + 8, 28 + 12 + 12],
            &[24, 28 + 8, 28 + 16 + 12],
            &[24, 28 + 12 + 12],
        ],
    ),
];

/// Whether the frames that were copied are the ones that a real unwind saved.
/// The values at the offsets in `dead` must be 0.
pub fn same(copied: &[u8], unwound: &Suspended, dead: &[usize]) -> bool {
    let mut expected = unwound.frames();
    for start in dead {
        expected[*start..start + 4].fill(0);
    }
    copied == expected
}
