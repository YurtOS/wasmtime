//! Remove block parameters that a single incoming edge determines or that
//! nothing reads.
//!
//! Constant-phi removal deletes a parameter when one value outside the
//! block parameters flows into it. It keeps a parameter whose only incoming
//! value is another block's parameter, and one that receives several values
//! but is never read. This pass removes both:
//!
//! * A block with a single incoming edge needs no parameters: each one is
//!   the argument on that edge, which is available in the block since the
//!   edge's source dominates it.
//!
//! * A parameter that no instruction reads, directly or through the
//!   parameters it is passed to, can go with its arguments. A `try_call`'s
//!   exception-table context reads its values. A request for the location
//!   of a value at a call is not a read: a parameter only requested goes.
//!
//! The parameters of the entry block are never removed, nor those of a block
//! that a `try_call` or `try_call_indirect` targets, whose arguments may be
//! the call's results or exception payloads.

use crate::ir::{Block, BlockArg, BlockCall, Function, Inst, Value, ValueDef};
use crate::timing;
use crate::{FxHashMap, trace};
use alloc::vec::Vec;
use cranelift_entity::{EntitySet, SecondaryMap};
use smallvec::SmallVec;

/// For each block to edit, which of its parameters to keep, in order.
type Keep = FxHashMap<Block, SmallVec<[bool; 8]>>;

/// The incoming edges of every block.
struct Edges {
    /// The number of incoming edges of each block. An instruction that
    /// targets a block several times counts several times.
    count: SecondaryMap<Block, u32>,
    /// The last incoming edge seen for each block: its branch and the
    /// index of the edge among the branch's destinations.
    last: SecondaryMap<Block, Option<(Inst, usize)>>,
    /// The blocks whose parameters stay: the entry block and the targets of
    /// `try_call`s.
    pinned: EntitySet<Block>,
}

impl Edges {
    fn new(func: &Function, entry: Block) -> Self {
        let mut edges = Edges {
            count: SecondaryMap::new(),
            last: SecondaryMap::new(),
            pinned: EntitySet::new(),
        };
        edges.pinned.insert(entry);
        for block in func.layout.blocks() {
            let Some(inst) = func.layout.last_inst(block) else {
                continue;
            };
            let data = &func.dfg.insts[inst];
            let dests = data.branch_destination(&func.dfg.jump_tables, &func.dfg.exception_tables);
            for (ix, call) in dests.iter().enumerate() {
                let target = call.block(&func.dfg.value_lists);
                edges.count[target] += 1;
                edges.last[target] = Some((inst, ix));
                if data.exception_table().is_some() {
                    edges.pinned.insert(target);
                }
            }
        }
        edges
    }
}

/// Remove the parameters of blocks with a single incoming edge, then the
/// parameters that nothing reads.
pub fn do_remove_block_params(func: &mut Function) {
    let _tt = timing::remove_block_params();
    let Some(entry) = func.layout.entry_block() else {
        return;
    };
    let edges = Edges::new(func, entry);
    remove_single_edge_params(func, &edges);
    remove_dead_params(func, &edges);
}

/// Replace the parameters of each block that has a single incoming edge by
/// the arguments on that edge.
fn remove_single_edge_params(func: &mut Function, edges: &Edges) {
    let mut keep = Keep::default();
    let mut replacements = Vec::new();
    for block in func.layout.blocks() {
        let params = func.dfg.block_params(block);
        if params.is_empty() || edges.pinned.contains(block) || edges.count[block] != 1 {
            continue;
        }
        let (inst, ix) = edges.last[block].unwrap();
        let call = func.dfg.insts[inst]
            .branch_destination(&func.dfg.jump_tables, &func.dfg.exception_tables)[ix];
        for (&param, arg) in params.iter().zip(call.args(&func.dfg.value_lists)) {
            let BlockArg::Value(arg) = arg else {
                unreachable!("only try_call edges carry non-value arguments");
            };
            replacements.push((param, arg));
        }
        keep.insert(block, params.iter().map(|_| false).collect());
    }
    retain_params(func, &keep);
    for (param, arg) in replacements {
        trace!("remove_block_params: {param} has a single incoming value {arg}");
        func.dfg.change_to_alias(param, arg);
    }
}

/// Remove the parameters that no instruction reads, directly or through
/// other block parameters.
fn remove_dead_params(func: &mut Function, edges: &Edges) {
    let dfg = &func.dfg;
    let mut live = EntitySet::<Value>::new();
    let mut worklist = Vec::new();
    let mut mark = |value: Value, worklist: &mut Vec<Value>| {
        let value = dfg.resolve_aliases(value);
        if matches!(dfg.value_def(value), ValueDef::Param(..)) && live.insert(value) {
            worklist.push(value);
        }
    };

    // The values each parameter is passed, from all its incoming edges.
    let mut passed: FxHashMap<Value, SmallVec<[Value; 2]>> = FxHashMap::default();
    for block in func.layout.blocks() {
        if edges.pinned.contains(block) {
            for &param in dfg.block_params(block) {
                mark(param, &mut worklist);
            }
        }
        for inst in func.layout.block_insts(block) {
            // Every value the instruction reads (`DataFlowGraph::inst_values`)
            // except its block-call arguments, which are followed below: its
            // arguments and its exception table's context values.
            let contexts = dfg.insts[inst]
                .exception_table()
                .into_iter()
                .flat_map(|et| dfg.exception_tables[et].contexts());
            for arg in dfg.inst_args(inst).iter().copied().chain(contexts) {
                mark(arg, &mut worklist);
            }
            for call in dfg.insts[inst].branch_destination(&dfg.jump_tables, &dfg.exception_tables)
            {
                let params = dfg.block_params(call.block(&dfg.value_lists));
                for (&param, arg) in params.iter().zip(call.args(&dfg.value_lists)) {
                    if let Some(arg) = arg.as_value() {
                        passed.entry(param).or_default().push(arg);
                    }
                }
            }
        }
    }
    while let Some(param) = worklist.pop() {
        for &arg in passed.get(&param).into_iter().flatten() {
            mark(arg, &mut worklist);
        }
    }

    let mut keep = Keep::default();
    for block in func.layout.blocks() {
        let params = dfg.block_params(block);
        if params.iter().any(|&param| !live.contains(param)) {
            trace!("remove_block_params: dead parameters in {block}");
            keep.insert(block, params.iter().map(|&p| live.contains(p)).collect());
        }
    }
    retain_params(func, &keep);
}

/// Remove the parameters `keep` does not keep, and their arguments on every
/// incoming edge.
fn retain_params(func: &mut Function, keep: &Keep) {
    if keep.is_empty() {
        return;
    }
    let mut args = Vec::new();
    let layout = &func.stencil.layout;
    let dfg = &mut func.stencil.dfg;
    for block in layout.blocks() {
        let Some(inst) = layout.last_inst(block) else {
            continue;
        };
        let dests =
            dfg.insts[inst].branch_destination_mut(&mut dfg.jump_tables, &mut dfg.exception_tables);
        for call in dests {
            let target = call.block(&dfg.value_lists);
            let Some(mask) = keep.get(&target) else {
                continue;
            };
            args.extend(call.args(&dfg.value_lists));
            let mut mask = mask.iter();
            args.retain(|_| *mask.next().unwrap());
            // Like constant-phi removal, this leaks the old argument list.
            *call = BlockCall::new(target, args.drain(..), &mut dfg.value_lists);
        }
    }
    for (&block, mask) in keep {
        // Remove from the right: `remove_block_param` shifts the parameters
        // after the one removed.
        for (ix, &kept) in mask.iter().enumerate().rev() {
            if !kept {
                let param = dfg.block_params(block)[ix];
                dfg.remove_block_param(param);
            }
        }
    }
}
