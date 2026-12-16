//! Requests for the values of locals at chosen calls of one function, and
//! the answers once its machine code exists.
//!
//! Nothing here may change the function: values are looked up without
//! creating block parameters, and a value that cannot be named that way is
//! reported as missing.

use cranelift_codegen::entity::EntityRef;
use cranelift_codegen::ir::{Block, Inst, Value};
use cranelift_codegen::{CallValue, CallValues};
use cranelift_frontend::{FunctionBuilder, Variable};
use std::collections::BTreeMap;
use std::sync::Arc;
use wasmparser::{FuncValidator, Operator, ValType, WasmModuleResources};
use wasmtime_environ::{
    CallSite, CallSites, FunctionCallSites, FunctionDeclined, Missing, Place, Saved, SavedType,
    SavedValue, SiteDeclined,
};

/// A local at a call: its value, known now or to be found at the end.
enum Local {
    Now(Value),
    AtEntry(Block),
    Asked(Result<usize, Missing>),
}

enum Slot {
    Const,
    Local(u32, SavedType, Local),
}

/// The calls of one function that were asked about.
pub(crate) struct Tracker {
    all: Arc<CallSites>,
    func: u32,
    next_ordinal: u32,
    indirect: bool,
    /// Calls that were translated.
    calls: BTreeMap<u32, Call>,
    answer: FunctionCallSites,
}

/// A translated call: its instruction, and its values as known so far or
/// why they are refused.
struct Call {
    inst: Inst,
    slots: Result<Vec<Slot>, SiteDeclined>,
}

/// State kept between the two hooks around one call operator.
pub(crate) struct Open {
    ordinal: u32,
    first_inst: usize,
    slots: Result<Vec<Slot>, SiteDeclined>,
}

impl Tracker {
    /// A tracker for the function with this index, if it has requests.
    pub(crate) fn new(all: &Option<Arc<CallSites>>, func: u32) -> Option<Tracker> {
        let all = all.as_ref()?;
        all.requests.get(&func)?;
        Some(Tracker {
            all: all.clone(),
            func,
            next_ordinal: 0,
            indirect: false,
            calls: BTreeMap::new(),
            answer: FunctionCallSites::default(),
        })
    }

    fn decline(&mut self, ordinal: u32, reason: SiteDeclined) {
        self.answer.sites.insert(
            ordinal,
            CallSite {
                return_address: None,
                values: Err(reason),
            },
        );
    }

    /// Call before translating each operator.
    pub(crate) fn before(
        &mut self,
        op: &Operator<'_>,
        reachable: bool,
        validator: &FuncValidator<impl WasmModuleResources>,
        builder: &FunctionBuilder<'_>,
    ) -> Option<Open> {
        let indirect = match op {
            Operator::Call { .. } => false,
            Operator::CallIndirect { .. } => true,
            _ => return None,
        };
        let ordinal = self.next_ordinal;
        self.next_ordinal += 1;
        let all = self.all.clone();
        let values = all.requests[&self.func].get(&ordinal)?;
        self.indirect |= indirect;
        if !reachable {
            self.decline(ordinal, SiteDeclined::Unreachable);
            return None;
        }
        // Values that are refused leave the call its return address.
        let slots = values
            .iter()
            .map(|value| {
                let &SavedValue::Local { index, ty } = value else {
                    return Ok(Slot::Const);
                };
                let actual = match validator.get_local_type(index) {
                    Some(ValType::I32) => SavedType::I32,
                    Some(ValType::I64) => SavedType::I64,
                    Some(ValType::F32) => SavedType::F32,
                    Some(ValType::F64) => SavedType::F64,
                    Some(_) => return Err(SiteDeclined::UnsupportedType(index)),
                    None => return Err(SiteDeclined::NoSuchLocal(index)),
                };
                if actual != ty {
                    return Err(SiteDeclined::TypeMismatch(index));
                }
                let local = match builder.var_in_current_block(Variable::from_u32(index)) {
                    Some(value) => Local::Now(value),
                    None => Local::AtEntry(builder.current_block().unwrap()),
                };
                Ok(Slot::Local(index, actual, local))
            })
            .collect();
        Some(Open {
            ordinal,
            first_inst: builder.func.dfg.num_insts(),
            slots,
        })
    }

    /// Call after translating an operator for which `before` returned
    /// something.
    pub(crate) fn after(&mut self, open: Open, builder: &FunctionBuilder<'_>) {
        // The call itself is the last call instruction the operator made;
        // any before it prepare the callee.
        let dfg = &builder.func.dfg;
        let call = (open.first_inst..dfg.num_insts())
            .rev()
            .map(Inst::new)
            .find(|&inst| dfg.insts[inst].opcode().is_safepoint());
        match call {
            Some(inst) => {
                let slots = open.slots;
                self.calls.insert(open.ordinal, Call { inst, slots });
            }
            None => self.decline(open.ordinal, SiteDeclined::NotEmitted),
        }
    }

    /// Call when the whole body is translated and every block is sealed,
    /// before the builder is finalized. Makes the requests.
    pub(crate) fn finish(mut self, builder: &mut FunctionBuilder<'_>) -> Pending {
        let all = self.all.clone();
        for &ordinal in all.requests[&self.func].keys() {
            if ordinal >= self.next_ordinal {
                self.decline(ordinal, SiteDeclined::NoSuchCall);
            }
        }
        if self.indirect {
            self.answer = FunctionCallSites {
                declined: Some(FunctionDeclined::IndirectCall),
                sites: BTreeMap::new(),
            };
            self.calls.clear();
        }
        // The builder cannot change while its entries are read, so each
        // local is looked for once per block however often it is listed.
        // The entries keep what they find for one local at a time, so the
        // questions are asked one local after another.
        let mut at_entry = BTreeMap::new();
        for call in self.calls.values() {
            for slot in call.slots.iter().flatten() {
                if let &Slot::Local(index, _, Local::AtEntry(block)) = slot {
                    at_entry.insert((index, block), None);
                }
            }
        }
        let mut entries = builder.var_entries();
        for (&(index, block), value) in &mut at_entry {
            *value = entries.get(Variable::from_u32(index), block);
        }
        let mut requests = Vec::with_capacity(self.calls.len());
        for (ordinal, call) in &mut self.calls {
            let mut values = Vec::new();
            for slot in call.slots.iter_mut().flatten() {
                let Slot::Local(index, _, local) = slot else {
                    continue;
                };
                let value = match *local {
                    Local::Now(value) => Some(value),
                    Local::AtEntry(block) => at_entry[&(*index, block)],
                    Local::Asked(_) => unreachable!(),
                };
                *local = Local::Asked(match value {
                    Some(value) => {
                        values.push(value);
                        Ok(values.len() - 1)
                    }
                    None => Err(Missing::Join),
                });
            }
            requests.push((call.inst, *ordinal, values));
        }
        for (inst, ordinal, values) in requests {
            builder.func.dfg.request_call_values(inst, ordinal, &values);
        }
        Pending(self)
    }
}

/// Requests made for one function, waiting for its machine code.
pub(crate) struct Pending(Tracker);

impl Pending {
    /// Record the answers for the function.
    pub(crate) fn complete(self, answers: &[CallValues]) {
        let Tracker {
            all,
            func,
            calls,
            mut answer,
            ..
        } = self.0;
        let answers: BTreeMap<u32, &CallValues> = answers.iter().map(|a| (a.tag, a)).collect();
        for (ordinal, Call { slots, .. }) in calls {
            let Some(found) = answers.get(&ordinal) else {
                answer.sites.insert(
                    ordinal,
                    CallSite {
                        return_address: None,
                        values: Err(SiteDeclined::NotEmitted),
                    },
                );
                continue;
            };
            let values = slots.map(|slots| {
                slots
                    .into_iter()
                    .map(|slot| match slot {
                        Slot::Const => Saved::Const,
                        Slot::Local(index, ty, Local::Asked(asked)) => Saved::Local {
                            index,
                            ty,
                            place: asked.and_then(|i| place(found.values[i])),
                        },
                        Slot::Local(..) => unreachable!(),
                    })
                    .collect()
            });
            answer.sites.insert(
                ordinal,
                CallSite {
                    return_address: Some(found.ret_addr),
                    values,
                },
            );
        }
        all.answers.lock().unwrap().insert(func, answer);
    }
}

fn place(value: CallValue) -> Result<Place, Missing> {
    match value {
        CallValue::Frame(offset) => Ok(Place::Stack(offset)),
        CallValue::Register { class, hw_enc } => Ok(Place::Register(class, hw_enc)),
        CallValue::Const(bits) => Ok(Place::Known(bits)),
        CallValue::NotComputed => Err(Missing::NotComputed),
        CallValue::NoRegister => Err(Missing::NoRegister),
        CallValue::NotLive => Err(Missing::NotLive),
        CallValue::Clobbered => Err(Missing::Clobbered),
        CallValue::Unverified => Err(Missing::Unverified),
        CallValue::Allocator => Err(Missing::Allocator),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn places() {
        let register = |class, hw_enc| place(CallValue::Register { class, hw_enc });
        assert_eq!(register(0, 3), Ok(Place::Register(0, 3)));
        assert_eq!(register(0, 12), Ok(Place::Register(0, 12)));
        assert_eq!(register(1, 6), Ok(Place::Register(1, 6)));
        assert_eq!(place(CallValue::Frame(-40)), Ok(Place::Stack(-40)));
        assert_eq!(place(CallValue::Const(7)), Ok(Place::Known(7)));
        assert_eq!(place(CallValue::Unverified), Err(Missing::Unverified));
        assert_eq!(place(CallValue::Allocator), Err(Missing::Allocator));
        assert_eq!(place(CallValue::NotLive), Err(Missing::NotLive));
    }
}
