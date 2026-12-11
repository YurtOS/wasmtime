//! Forward a plain integer load into a two-way join when both incoming edges
//! already have the value. A returning call always kills availability.
use cranelift_codegen::flowgraph::ControlFlowGraph;
use cranelift_codegen::ir::{self, Function, Inst, InstructionData, Opcode, Value};

fn barrier(f: &Function, inst: Inst) -> bool {
    let data = &f.dfg.insts[inst];
    let op = data.opcode();
    op.can_store()
        || op.is_call()
        || op.other_side_effects()
        || matches!(
            op,
            Opcode::AtomicLoad | Opcode::Fence | Opcode::SequencePoint | Opcode::Debugtrap
        )
        || data.memflags_data(&f.dfg).is_some_and(|m| m.volatile())
}

fn available(
    f: &Function,
    cfg: &ControlFlowGraph,
    mut block: ir::Block,
    load: Inst,
) -> Option<Value> {
    let ty = f.dfg.value_type(f.dfg.first_result(load));
    for _ in 0..6 {
        let mut inst = f.layout.last_inst(block)?;
        loop {
            let data = &f.dfg.insts[inst];
            if data == &f.dfg.insts[load] && f.dfg.value_type(f.dfg.first_result(inst)) == ty {
                return Some(f.dfg.first_result(inst));
            }
            if !matches!(data.opcode(), Opcode::Jump | Opcode::Brif) && barrier(f, inst) {
                return None;
            }
            match f.layout.prev_inst(inst) {
                Some(prev) => inst = prev,
                None => break,
            }
        }
        let mut preds = cfg.pred_iter(block);
        let pred = preds.next()?;
        if preds.next().is_some()
            || !matches!(f.dfg.insts[pred.inst].opcode(), Opcode::Jump | Opcode::Brif)
        {
            return None;
        }
        block = pred.block;
    }
    None
}

pub(super) fn run(f: &mut Function) {
    let Some(ctx) = f.special_param(ir::ArgumentPurpose::VMContext) else {
        return;
    };
    // Experimental profitability cutoff from the Wasmtime 51 measurements.
    const MIN_INSTRUCTIONS: usize = 512;
    if f.layout
        .blocks()
        .flat_map(|block| f.layout.block_insts(block))
        .nth(MIN_INSTRUCTIONS - 1)
        .is_none()
    {
        return;
    }
    let cfg = ControlFlowGraph::with_function(f);
    let blocks = f.layout.blocks().collect::<Vec<_>>();
    for block in blocks {
        let preds = cfg.pred_iter(block).collect::<Vec<_>>();
        if preds.len() != 2
            || preds.iter().any(|p| {
                p.block == block
                    || !matches!(f.dfg.insts[p.inst].opcode(), Opcode::Jump | Opcode::Brif)
            })
        {
            continue;
        }
        for inst in f.layout.block_insts(block).collect::<Vec<_>>() {
            if barrier(f, inst) {
                break;
            }
            let InstructionData::Load {
                opcode: Opcode::Load,
                arg,
                flags,
                ..
            } = f.dfg.insts[inst]
            else {
                continue;
            };
            let flags = f.dfg.mem_flags[flags];
            let result = f.dfg.first_result(inst);
            let ty = f.dfg.value_type(result);
            if arg != ctx || !ty.is_int() || !flags.notrap() || flags.volatile() || flags.readonly()
            {
                continue;
            }
            let Some(values) = preds
                .iter()
                .map(|p| available(f, &cfg, p.block, inst))
                .collect::<Option<Vec<_>>>()
            else {
                continue;
            };
            // A predecessor in a loop may reach this load. Leave cyclic value
            // construction to a full SSA availability analysis.
            if values.contains(&result) {
                continue;
            }
            let phi = f.dfg.append_block_param(block, ty);
            for (p, val) in preds.iter().zip(values) {
                let dfg = &mut f.dfg;
                for dest in dfg.insts[p.inst]
                    .branch_destination_mut(&mut dfg.jump_tables, &mut dfg.exception_tables)
                {
                    if dest.block(&dfg.value_lists) == block {
                        dest.append_argument(val, &mut dfg.value_lists);
                    }
                }
            }
            f.dfg.clear_results(inst);
            f.dfg.change_to_alias(result, phi);
            f.layout.remove_inst(inst);
        }
    }
}
