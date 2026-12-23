//! Defects that the comparison with a real unwind must find.

use super::*;
use crate::*;
use core::cell::Cell;
use harness::{CALLS, Guest};
use wasmtime_environ::yurt_suspend::Value;

#[expect(dead_code, reason = "the integration tests use the rest")]
#[path = "../../../../../tests/yurt_copy_frames/harness.rs"]
mod harness;

#[derive(Clone, Copy, Debug, PartialEq)]
enum Defect {
    /// Two values of a call are looked up at each other's place.
    SwappedPlaces,
    /// The last value of a call is missing.
    DroppedValue,
    /// Each saved register is restored from the slot of the next one.
    ShiftedRegister,
}

std::thread_local! {
    static DEFECT: Cell<Option<Defect>> = const { Cell::new(None) };
    /// How often the defect changed something.
    static SEEDED: Cell<u32> = const { Cell::new(0) };
}

pub(super) fn seed_defect(
    values: impl Iterator<Item = Result<Value>>,
    saved: impl Iterator<Item = (Register, i32)>,
) -> (
    impl Iterator<Item = Result<Value>>,
    impl Iterator<Item = (Register, i32)>,
) {
    let mut values: Vec<_> = values.map(|value| value.unwrap()).collect();
    let mut saved: Vec<_> = saved.collect();
    let seeded = match DEFECT.get() {
        None => false,
        Some(Defect::SwappedPlaces) => {
            let mut kept =
                (0..values.len()).filter(|i| !matches!(values[*i].place, Place::Constant(_)));
            let first = kept.next();
            let second = kept.find(|i| values[*i].place != values[first.unwrap()].place);
            if let (Some(first), Some(second)) = (first, second) {
                let place = values[first].place;
                values[first].place = values[second].place;
                values[second].place = place;
            }
            second.is_some()
        }
        Some(Defect::DroppedValue) => values.pop().is_some(),
        Some(Defect::ShiftedRegister) => {
            let mut offsets: Vec<_> = saved.iter().map(|(_, offset)| *offset).collect();
            let one = offsets.len().min(1);
            offsets.rotate_left(one);
            for ((_, offset), next) in saved.iter_mut().zip(offsets) {
                *offset = next;
            }
            saved.len() > 1
        }
    };
    SEEDED.set(SEEDED.get() + u32::from(seeded));
    (values.into_iter().map(Ok), saved.into_iter())
}

/// How many copies differ from a real unwind.
fn differences(defect: Option<Defect>) -> u32 {
    DEFECT.set(defect);
    SEEDED.set(0);
    let [module, stock] = harness::modules();
    let mut different = 0;
    for (name, pauses, dead) in CALLS {
        for pause in 0..pauses {
            let unwound = Guest::new(&stock).suspend(name, 5, pause);
            let bytes = Guest::new(&module).copy(name, 5, pause, usize::MAX);
            let same = harness::same(&bytes.unwrap(), &unwound, dead[pause as usize]);
            different += u32::from(!same);
        }
    }
    DEFECT.set(None);
    different
}

#[test]
fn the_comparison_finds_defects() {
    assert_eq!(differences(None), 0);
    assert_eq!(SEEDED.get(), 0);
    for defect in [
        Defect::SwappedPlaces,
        Defect::DroppedValue,
        Defect::ShiftedRegister,
    ] {
        let different = differences(Some(defect));
        assert!(SEEDED.get() > 0 && different > 0, "{defect:?} is not found");
    }
}
