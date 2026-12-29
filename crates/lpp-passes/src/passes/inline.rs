//! Bounded whole-program MIR inliner & closure devirtualizer.
//!
//! All L++ modules are already present in a single `MirProgram`, so small
//! direct calls and uniquely-resolved closure calls (including multi-block
//! functions and POD struct/enum/tuple helpers) can be inlined directly into
//! callers before ownership lowering. This unlocks stack (`Frame`) promotion
//! of non-escaping POD structs/enums and lets LLVM/Cranelift scalarize them
//! into registers with zero heap or ARC overhead.

use std::collections::{BTreeMap, BTreeSet, VecDeque};

use lpp_mir::{
    BasicBlockId, Constant, Instruction, InstructionId, InstructionKind, MirFunctionId,
    MirFunctionKind, MirInvariant, MirLocal, MirLocalId, MirLocalKind, MirPlaceId, MirProgram,
    Operand, PlaceProjection, Rvalue, Terminator,
};
use lpp_types::{PrimitiveType, TypeId, TypeInterner, TypeKind};

use crate::{MirPass, PassContext, PassFailure};

const MAX_INLINE_BLOCKS: usize = 24;
const MAX_INLINE_INSTRUCTIONS: usize = 96;
const MAX_EXPLICIT_INLINE_BLOCKS: usize = 48;
const MAX_EXPLICIT_INLINE_INSTRUCTIONS: usize = 192;
const MAX_CALLER_BLOCKS: usize = 256;

const IN_PLACE_PRESERVED: &[MirInvariant] = &[
    MirInvariant::References,
    MirInvariant::ControlFlow,
    MirInvariant::Types,
    MirInvariant::DefiniteInitialization,
    MirInvariant::Ownership,
    MirInvariant::NoOwningCycles,
    MirInvariant::OwnershipBalance,
];

/// Inline small direct callees and devirtualized closure calls.
/// `hot_callees = None` enables every eligible callee; `Some(ids)` restricts
/// the pass to a profile-selected hot set.
#[derive(Debug, Clone, Default)]
pub struct InlinePass {
    hot_callees: Option<BTreeSet<MirFunctionId>>,
    explicit_only: bool,
}

impl InlinePass {
    #[must_use]
    pub fn whole_program() -> Self {
        Self {
            hot_callees: None,
            explicit_only: false,
        }
    }

    #[must_use]
    pub fn explicit_inline_only() -> Self {
        Self {
            hot_callees: None,
            explicit_only: true,
        }
    }

    #[must_use]
    pub fn profile_guided(hot_callees: BTreeSet<MirFunctionId>) -> Self {
        Self {
            hot_callees: Some(hot_callees),
            explicit_only: false,
        }
    }
}

impl MirPass for InlinePass {
    fn name(&self) -> &'static str {
        "whole-program-inline"
    }

    fn preserved(&self) -> &'static [MirInvariant] {
        IN_PLACE_PRESERVED
    }

    fn run(
        &mut self,
        program: &mut MirProgram,
        context: &PassContext<'_>,
    ) -> Result<(), PassFailure> {
        let agg_pod_cache = build_agg_pod_cache(program, context.types);
        let callers: Vec<_> = program.functions().map(|(id, _)| id).collect();

        // Foreign code can observe task counters, even for a pure task.
        let fuse_awaits = !self.explicit_only
            && self.hot_callees.is_none()
            && program.external_function_count() == 0
            && callers
                .iter()
                .all(|&id| program.function_attrs(id).export_name.is_none());

        for caller_id in callers {
            let mut worklist: VecDeque<BasicBlockId> = {
                let Some(caller) = program.function(caller_id) else {
                    continue;
                };
                program.function_blocks(caller).iter().copied().collect()
            };

            // Rejected calls can share analysis until the next splice.
            let mut facts = std::cell::OnceCell::new();
            let mut inlined_closure = false;
            let mut safety_iters = 0usize;
            while let Some(block_id) = worklist.pop_front() {
                safety_iters += 1;
                if safety_iters > 2048 {
                    break;
                }
                let caller_block_count = program
                    .function(caller_id)
                    .map_or(usize::MAX, |f| program.function_blocks(f).len());
                if caller_block_count > MAX_CALLER_BLOCKS {
                    break;
                }

                let Some(block) = program.block(block_id) else {
                    continue;
                };
                let instructions: Vec<InstructionId> = program.block_instructions(block).to_vec();
                let caller_facts =
                    || facts.get_or_init(|| analyze_function_locals(program, caller_id));

                for (inst_idx, &instruction_id) in instructions.iter().enumerate() {
                    let Some(instruction) = program.instruction(instruction_id) else {
                        continue;
                    };
                    let InstructionKind::Assign {
                        target,
                        value: Rvalue::Call { callee, arguments },
                    } = instruction.kind
                    else {
                        continue;
                    };

                    let arguments = program.operands(arguments);

                    let resolved = match callee {
                        Operand::Function(callee_id) => Some((callee_id, Vec::new())),
                        Operand::Copy(fn_local) => resolve_unique_closure(caller_facts(), fn_local),
                        _ => None,
                    };
                    let Some((callee_id, capture_args)) = resolved else {
                        continue;
                    };

                    if caller_id == callee_id
                        || (self.explicit_only && !program.function_attrs(callee_id).is_inline)
                        || self.hot_callees.as_ref().is_some_and(|hot| {
                            !hot.contains(&callee_id)
                                && !program.function_attrs(callee_id).is_inline
                        })
                    {
                        continue;
                    }

                    let target = if program
                        .function(callee_id)
                        .is_some_and(|f| f.kind == MirFunctionKind::Async)
                    {
                        if !fuse_awaits
                            || !matches!(callee, Operand::Function(_))
                            || !is_single_def_immutable(caller_facts(), target)
                            || !is_pure_int_task(program, context.types, callee_id, arguments.len())
                        {
                            continue;
                        }
                        let Some(result) = sole_immediate_await(
                            program,
                            caller_id,
                            target,
                            instructions.get(inst_idx + 1),
                        ) else {
                            continue;
                        };
                        result
                    } else if is_eligible_callee(
                        program,
                        context.types,
                        &agg_pod_cache,
                        callee_id,
                        &capture_args,
                        facts.get(),
                    ) {
                        target
                    } else {
                        continue;
                    };

                    inlined_closure |= matches!(callee, Operand::Copy(_));
                    // Constant arguments need no caller-local substitution proof.
                    let substitution_facts = capture_args
                        .iter()
                        .chain(arguments)
                        .any(|arg| matches!(arg, Operand::Copy(_)))
                        .then(caller_facts);
                    let arguments = arguments.to_vec();
                    let next_block = inline_call_site(
                        program,
                        caller_id,
                        block_id,
                        inst_idx,
                        target,
                        callee_id,
                        &capture_args,
                        &arguments,
                        substitution_facts,
                    )
                    .map_err(|_| PassFailure {
                        message: "MIR storage exhausted while inlining",
                    })?;
                    facts.take();
                    // A single-block splice rewrites the current block in place.
                    worklist.push_front(next_block.unwrap_or(block_id));
                    break;
                }
            }
            if !self.explicit_only && self.hot_callees.is_none() {
                fold_pod_bindings(program, caller_id, &agg_pod_cache).map_err(|_| PassFailure {
                    message: "MIR storage exhausted folding POD bindings",
                })?;
            }
            if inlined_closure {
                remove_unused_closures(program, context.types, caller_id).map_err(|_| {
                    PassFailure {
                        message: "MIR storage exhausted removing unused closures",
                    }
                })?;
            }
        }
        Ok(())
    }
}

// A fresh POD result followed immediately by its only copy can be written
// straight to the final binding. This avoids a second owner (or a byte copy
// for Frame slots). Restrict both definitions to the same block and keep
// mutable bindings, managed fields and other uses out of this rewrite.
fn fold_pod_bindings(
    program: &mut MirProgram,
    caller: MirFunctionId,
    pod: &BTreeMap<TypeId, bool>,
) -> Result<(), lpp_mir::StorageExhausted> {
    let function = program.function(caller).unwrap();
    if !program.function_locals(function).iter().any(|&local| {
        let desc = program.local(local).unwrap();
        desc.kind == MirLocalKind::User && !desc.mutable && pod.get(&desc.ty) == Some(&true)
    }) {
        return Ok(());
    }
    let blocks = program.function_blocks(function).to_vec();
    let mut reads = BTreeMap::<MirLocalId, usize>::new();
    let mut defs = BTreeMap::<MirLocalId, usize>::new();
    let mut read = |op| {
        if let Operand::Copy(local) = op {
            *reads.entry(local).or_default() += 1;
        }
    };
    for &block in &blocks {
        let block = program.block(block).unwrap();
        for &id in program.block_instructions(block) {
            let kind = program.instruction(id).unwrap().kind;
            let target = match kind {
                InstructionKind::Assign { target, .. } => target,
                InstructionKind::Store { place, .. } => program.place(place).unwrap().root,
            };
            *defs.entry(target).or_default() += 1;
            lpp_mir::instruction_operands(program, kind)
                .into_iter()
                .for_each(&mut read);
        }
        lpp_mir::terminator_operands(block.terminator)
            .into_iter()
            .for_each(&mut read);
    }
    for block in blocks {
        let ids = program
            .block_instructions(program.block(block).unwrap())
            .to_vec();
        let mut kept = Vec::with_capacity(ids.len());
        for &id in &ids {
            if let InstructionKind::Assign {
                target: dst,
                value: Rvalue::Use(Operand::Copy(src)),
            } = program.instruction(id).unwrap().kind
                && let Some(&prev) = kept.last()
                && let InstructionKind::Assign { target, value } =
                    program.instruction(prev).unwrap().kind
                && target == src
                && matches!(
                    value,
                    Rvalue::Call {
                        callee: Operand::Function(_),
                        ..
                    } | Rvalue::ConstructStruct { .. }
                        | Rvalue::ConstructVariant { .. }
                )
                && reads.get(&src) == Some(&1)
                && defs.get(&src) == Some(&1)
                && defs.get(&dst) == Some(&1)
            {
                let from = program.local(src).unwrap();
                let to = program.local(dst).unwrap();
                if from.kind == MirLocalKind::Temporary
                    && to.kind == MirLocalKind::User
                    && !to.mutable
                    && from.ty == to.ty
                    && pod.get(&to.ty) == Some(&true)
                {
                    program.instruction_mut(prev).unwrap().kind =
                        InstructionKind::Assign { target: dst, value };
                    continue;
                }
            }
            kept.push(id);
        }
        if kept.len() != ids.len() {
            program.set_block_instructions(block, &kept)?;
        }
    }
    Ok(())
}

// After devirtualization the capsule and copies of it can have no remaining
// consumer. Follow only single-definition aliases. A return, argument, capture,
// store, or any other real use keeps the entire chain feeding it alive.
fn remove_unused_closures(
    program: &mut MirProgram,
    types: &TypeInterner,
    caller: MirFunctionId,
) -> Result<(), lpp_mir::StorageExhausted> {
    let facts = analyze_function_locals(program, caller);
    if facts.make_closure.is_empty() {
        return Ok(());
    }
    let mut dead = BTreeSet::new();
    for &local in facts.make_closure.keys().chain(facts.copy_alias.keys()) {
        if !matches!(
            types.kind(program.local(local).unwrap().ty),
            TypeKind::Function { .. }
        ) {
            continue;
        }
        if let Some((id, captures)) = resolve_unique_closure(&facts, local)
            && program
                .function(id)
                .is_some_and(|f| f.kind == MirFunctionKind::Closure)
            && captures.iter().all(|op| match op {
                Operand::Copy(src) => is_scalar(types, program.local(*src).unwrap().ty),
                Operand::Constant(c) => is_scalar_constant(*c),
                Operand::Function(_) => false,
            })
        {
            dead.insert(local);
        }
    }
    let blocks = program
        .function_blocks(program.function(caller).unwrap())
        .to_vec();
    let mut used = Vec::new();
    for &block in &blocks {
        let block = program.block(block).unwrap();
        for &id in program.block_instructions(block) {
            let kind = program.instruction(id).unwrap().kind;
            if matches!(kind, InstructionKind::Assign { target, .. } if dead.contains(&target)) {
                continue;
            }
            used.extend(lpp_mir::instruction_operands(program, kind));
        }
        used.extend(lpp_mir::terminator_operands(block.terminator));
    }
    while let Some(op) = used.pop() {
        if let Operand::Copy(local) = op
            && dead.remove(&local)
            && let Some(&src) = facts.copy_alias.get(&local)
        {
            used.push(Operand::Copy(src));
        }
    }
    if !dead.is_empty() {
        for block in blocks {
            let ids = program.block_instructions(program.block(block).unwrap());
            let kept: Vec<_> = ids
                .iter()
                .copied()
                .filter(|&id| {
                    !matches!(program.instruction(id).unwrap().kind,
                    InstructionKind::Assign {target, ..} if dead.contains(&target))
                })
                .collect();
            if kept.len() != ids.len() {
                program.set_block_instructions(block, &kept)?;
            }
        }
    }
    Ok(())
}

struct FunctionLocalFacts {
    assign_count: BTreeMap<MirLocalId, usize>,
    store_count: BTreeMap<MirLocalId, usize>,
    make_closure: BTreeMap<MirLocalId, (MirFunctionId, Vec<Operand>)>,
    fn_alias: BTreeMap<MirLocalId, MirFunctionId>,
    copy_alias: BTreeMap<MirLocalId, MirLocalId>,
    place_roots: BTreeSet<MirLocalId>,
}

fn analyze_function_locals(program: &MirProgram, function_id: MirFunctionId) -> FunctionLocalFacts {
    let mut assign_count = BTreeMap::new();
    let mut store_count = BTreeMap::new();
    let mut make_closure = BTreeMap::new();
    let mut fn_alias = BTreeMap::new();
    let mut copy_alias = BTreeMap::new();
    let mut place_roots = BTreeSet::new();

    let Some(function) = program.function(function_id) else {
        return FunctionLocalFacts {
            assign_count,
            store_count,
            make_closure,
            fn_alias,
            copy_alias,
            place_roots,
        };
    };

    for &param in program.function_parameters(function) {
        *assign_count.entry(param).or_insert(0) += 1;
    }

    for &block_id in program.function_blocks(function) {
        let Some(block) = program.block(block_id) else {
            continue;
        };
        for &inst_id in program.block_instructions(block) {
            let Some(inst) = program.instruction(inst_id) else {
                continue;
            };
            match inst.kind {
                InstructionKind::Assign { target, value } => {
                    *assign_count.entry(target).or_insert(0) += 1;
                    match value {
                        Rvalue::MakeClosure { function, captures } => {
                            make_closure
                                .insert(target, (function, program.operands(captures).to_vec()));
                        }
                        Rvalue::Use(Operand::Function(fn_id)) => {
                            fn_alias.insert(target, fn_id);
                        }
                        Rvalue::Use(Operand::Copy(src)) => {
                            copy_alias.insert(target, src);
                        }
                        Rvalue::Load(place_id) => {
                            if let Some(p) = program.place(place_id) {
                                place_roots.insert(p.root);
                            }
                        }
                        _ => {}
                    }
                }
                InstructionKind::Store { place, .. } => {
                    if let Some(p) = program.place(place) {
                        *store_count.entry(p.root).or_insert(0) += 1;
                        place_roots.insert(p.root);
                    }
                }
            }
        }
    }

    FunctionLocalFacts {
        assign_count,
        store_count,
        make_closure,
        fn_alias,
        copy_alias,
        place_roots,
    }
}

fn is_single_def_immutable(facts: &FunctionLocalFacts, local: MirLocalId) -> bool {
    facts.assign_count.get(&local).copied().unwrap_or(0) == 1
        && facts.store_count.get(&local).copied().unwrap_or(0) == 0
}

fn resolve_unique_closure(
    facts: &FunctionLocalFacts,
    start: MirLocalId,
) -> Option<(MirFunctionId, Vec<Operand>)> {
    let mut cur = start;
    for _ in 0..8 {
        if facts.assign_count.get(&cur).copied().unwrap_or(0) != 1
            || facts.store_count.get(&cur).copied().unwrap_or(0) != 0
        {
            return None;
        }
        if let Some((cid, caps)) = facts.make_closure.get(&cur) {
            return Some((*cid, caps.clone()));
        }
        if let Some(&fid) = facts.fn_alias.get(&cur) {
            return Some((fid, Vec::new()));
        }
        cur = *facts.copy_alias.get(&cur)?;
    }
    None
}

fn build_agg_pod_cache(program: &MirProgram, types: &TypeInterner) -> BTreeMap<TypeId, bool> {
    let mut out = BTreeMap::new();
    for (agg_id, agg) in program.aggregates() {
        let struct_pod = program
            .aggregate_fields(agg)
            .iter()
            .all(|fid| program.field(*fid).is_some_and(|f| is_scalar(types, f.ty)));
        let variant_pod = program.aggregate_variants(agg).iter().all(|vid| {
            program.variant(*vid).is_some_and(|v| {
                program
                    .variant_fields(v)
                    .iter()
                    .all(|fid| program.field(*fid).is_some_and(|f| is_scalar(types, f.ty)))
            })
        });
        let _ = agg_id;
        out.insert(agg.ty, struct_pod && variant_pod);
    }
    out
}

fn is_inline_safe_type(
    types: &TypeInterner,
    agg_pod_cache: &BTreeMap<TypeId, bool>,
    ty: TypeId,
) -> bool {
    if is_scalar(types, ty) {
        return true;
    }
    match types.kind(ty) {
        TypeKind::Never | TypeKind::Primitive(PrimitiveType::Void) => true,
        TypeKind::Function { .. } => true,
        TypeKind::Nominal { .. } => agg_pod_cache.get(&ty).copied().unwrap_or(false),
        TypeKind::Tuple(elems) => types.list(elems).iter().all(|&e| is_scalar(types, e)),
        _ => false,
    }
}

// A straight-line, non-trapping integer computation cannot suspend, access
// worker-local state, observe scheduling, or require a managed task payload.
fn is_pure_int_task(
    program: &MirProgram,
    types: &TypeInterner,
    id: MirFunctionId,
    arity: usize,
) -> bool {
    use lpp_mir::BinaryOperator::{Add, BitAnd, BitOr, BitXor, Multiply, Subtract};
    let callee = program.function(id).unwrap();
    let attrs = program.function_attrs(id);
    let is_int = |ty| matches!(types.kind(ty), TypeKind::Primitive(PrimitiveType::Int));
    if attrs.is_noinline
        || attrs.is_cold
        || attrs.is_naked
        || attrs.is_interrupt
        || attrs.is_unsafe
        || program.function_blocks(callee).len() != 1
        || program.function_parameters(callee).len() != arity
        || !program.function_captures(callee).is_empty()
        || !is_int(callee.return_type)
        || !program
            .function_locals(callee)
            .iter()
            .all(|&l| is_int(program.local(l).unwrap().ty))
    {
        return false;
    }

    let block = program.block(callee.entry).unwrap();
    let instructions = program.block_instructions(block);
    matches!(block.terminator, Terminator::Return(Some(_)))
        && instructions.len() <= MAX_INLINE_INSTRUCTIONS
        && instructions.iter().all(|&i| {
            matches!(
                program.instruction(i).unwrap().kind,
                InstructionKind::Assign {
                    value: Rvalue::Use(_)
                        | Rvalue::Binary {
                            operator: Add | Subtract | Multiply | BitAnd | BitOr | BitXor,
                            ..
                        },
                    ..
                }
            )
        })
}

fn sole_immediate_await(
    program: &MirProgram,
    caller: MirFunctionId,
    task: MirLocalId,
    next: Option<&InstructionId>,
) -> Option<MirLocalId> {
    let next = *next?;
    let InstructionKind::Assign {
        target,
        value: Rvalue::Await(Operand::Copy(local)),
    } = program.instruction(next)?.kind
    else {
        return None;
    };
    if local != task || program.local(task)?.kind != MirLocalKind::Temporary {
        return None;
    }
    for &id in program.function_blocks(program.function(caller)?) {
        let block = program.block(id)?;
        if lpp_mir::terminator_operands(block.terminator).contains(&Operand::Copy(task)) {
            return None;
        }
        for &inst in program.block_instructions(block) {
            if inst != next
                && lpp_mir::instruction_operands(program, program.instruction(inst)?.kind)
                    .contains(&Operand::Copy(task))
            {
                return None;
            }
        }
    }
    Some(target)
}

fn is_eligible_callee(
    program: &MirProgram,
    types: &TypeInterner,
    agg_pod_cache: &BTreeMap<TypeId, bool>,
    callee_id: MirFunctionId,
    capture_args: &[Operand],
    caller_facts: Option<&FunctionLocalFacts>,
) -> bool {
    let Some(callee) = program.function(callee_id) else {
        return false;
    };
    let attrs = program.function_attrs(callee_id);
    if attrs.is_noinline || attrs.is_cold || attrs.is_naked || attrs.is_interrupt {
        return false;
    }
    let callee_captures = program.function_captures(callee);
    let callee_params = program.function_parameters(callee);
    let capture_count = callee_captures.len();
    if capture_count > callee_params.len() {
        return false;
    }
    match callee.kind {
        MirFunctionKind::Function => {
            if !callee_captures.is_empty() || !capture_args.is_empty() {
                return false;
            }
        }
        MirFunctionKind::Closure => {
            if capture_count != capture_args.len() {
                return false;
            }
            for cap in capture_args {
                match cap {
                    Operand::Constant(c) if is_scalar_constant(*c) => {}
                    Operand::Copy(local)
                        if caller_facts
                            .is_some_and(|facts| is_single_def_immutable(facts, *local)) => {}
                    _ => return false,
                }
            }
        }
        MirFunctionKind::Async => return false,
    }

    if !is_inline_safe_type(types, agg_pod_cache, callee.return_type) {
        return false;
    }
    for &local in program.function_locals(callee) {
        let Some(desc) = program.local(local) else {
            return false;
        };
        if !is_inline_safe_type(types, agg_pod_cache, desc.ty) {
            return false;
        }
    }

    let blocks = program.function_blocks(callee);
    let max_blocks = if attrs.is_inline {
        MAX_EXPLICIT_INLINE_BLOCKS
    } else {
        MAX_INLINE_BLOCKS
    };
    let max_insts = if attrs.is_inline {
        MAX_EXPLICIT_INLINE_INSTRUCTIONS
    } else {
        MAX_INLINE_INSTRUCTIONS
    };
    if blocks.is_empty() || blocks.len() > max_blocks {
        return false;
    }

    let capture_set: BTreeSet<MirLocalId> =
        callee_params[..capture_count].iter().copied().collect();
    let mut inst_count = 0usize;
    for &block_id in blocks {
        let Some(block) = program.block(block_id) else {
            return false;
        };
        let insts = program.block_instructions(block);
        inst_count += insts.len();
        if inst_count > max_insts {
            return false;
        }
        for &inst_id in insts {
            let Some(inst) = program.instruction(inst_id) else {
                return false;
            };
            match inst.kind {
                InstructionKind::Assign { target, value } => {
                    if capture_set.contains(&target) {
                        return false;
                    }
                    match value {
                        Rvalue::Await(_)
                        | Rvalue::Spawn(_)
                        | Rvalue::ExternalCall { .. }
                        | Rvalue::MakeClosure { .. } => return false,
                        Rvalue::Call {
                            callee: Operand::Function(target_fn),
                            ..
                        } if target_fn == callee_id => return false,
                        _ => {}
                    }
                }
                InstructionKind::Store { place, .. } => {
                    if let Some(p) = program.place(place)
                        && capture_set.contains(&p.root)
                    {
                        return false;
                    }
                }
            }
        }
    }
    true
}

#[allow(clippy::too_many_arguments)]
fn inline_call_site(
    program: &mut MirProgram,
    caller_id: MirFunctionId,
    block_id: BasicBlockId,
    inst_idx: usize,
    call_target: MirLocalId,
    callee_id: MirFunctionId,
    capture_args: &[Operand],
    arguments: &[Operand],
    caller_facts: Option<&FunctionLocalFacts>,
) -> Result<Option<BasicBlockId>, lpp_mir::StorageExhausted> {
    let callee_facts = analyze_function_locals(program, callee_id);

    let (
        callee_entry,
        callee_blocks,
        callee_params_all,
        callee_captures,
        callee_locals_all,
        single_block_term,
        caller_block_insts,
        caller_block_term,
        caller_block_origin,
    ) = {
        let callee = program.function(callee_id).expect("callee");
        let blocks = program.function_blocks(callee).to_vec();
        let params_all = program.function_parameters(callee).to_vec();
        let captures = program.function_captures(callee).to_vec();
        let locals_all = program.function_locals(callee).to_vec();
        let sbt = if blocks.len() == 1 {
            program.block(blocks[0]).map(|b| b.terminator)
        } else {
            None
        };
        let caller_block = program.block(block_id).expect("caller block");
        (
            callee.entry,
            blocks,
            params_all,
            captures,
            locals_all,
            sbt,
            program.block_instructions(caller_block).to_vec(),
            caller_block.terminator,
            caller_block.origin,
        )
    };
    let call_origin = program
        .instruction(caller_block_insts[inst_idx])
        .expect("call inst")
        .origin;

    let capture_count = callee_captures.len();
    let capture_params = &callee_params_all[..capture_count];
    let user_params = &callee_params_all[capture_count..];
    if user_params.len() != arguments.len() {
        return Ok(None);
    }

    let mut local_map: BTreeMap<MirLocalId, MirLocalId> = BTreeMap::new();
    let mut subst_ops: BTreeMap<MirLocalId, Operand> = BTreeMap::new();
    let mut new_caller_locals: Vec<MirLocalId> = Vec::new();
    let mut entry_inits: Vec<InstructionId> = Vec::new();

    // Map captures and user parameters cleanly.
    for (&callee_local, arg_op) in capture_params
        .iter()
        .zip(capture_args.iter())
        .chain(user_params.iter().zip(arguments.iter()))
    {
        let local_desc = *program.local(callee_local).expect("param/cap local");
        // Parameters start with assign_count == 1 (initial incoming binding); mutated
        // parameters have assign_count > 1 or store_count > 0.
        let is_mutated_in_callee = callee_facts
            .assign_count
            .get(&callee_local)
            .copied()
            .unwrap_or(0)
            > 1
            || callee_facts
                .store_count
                .get(&callee_local)
                .copied()
                .unwrap_or(0)
                > 0;
        let is_place_root = callee_facts.place_roots.contains(&callee_local);

        if !is_mutated_in_callee {
            match arg_op {
                Operand::Copy(caller_loc)
                    if caller_facts
                        .is_some_and(|facts| is_single_def_immutable(facts, *caller_loc)) =>
                {
                    local_map.insert(callee_local, *caller_loc);
                    continue;
                }
                Operand::Constant(c) if is_scalar_constant(*c) && !is_place_root => {
                    subst_ops.insert(callee_local, *arg_op);
                    continue;
                }
                _ => {}
            }
        }

        let cloned_local = program.alloc_local(MirLocal {
            ty: local_desc.ty,
            source: None,
            kind: MirLocalKind::Temporary,
            mutable: local_desc.mutable || is_mutated_in_callee,
            origin: local_desc.origin,
        })?;
        new_caller_locals.push(cloned_local);
        local_map.insert(callee_local, cloned_local);
        let init_inst = program.alloc_instruction(Instruction {
            kind: InstructionKind::Assign {
                target: cloned_local,
                value: Rvalue::Use(*arg_op),
            },
            origin: call_origin,
        })?;
        entry_inits.push(init_inst);
    }

    let param_set: BTreeSet<MirLocalId> = callee_params_all.iter().copied().collect();
    for callee_local in callee_locals_all {
        if param_set.contains(&callee_local) {
            continue;
        }
        let local_desc = *program.local(callee_local).expect("callee local");
        let cloned_local = program.alloc_local(MirLocal {
            ty: local_desc.ty,
            source: None,
            kind: MirLocalKind::Temporary,
            mutable: local_desc.mutable,
            origin: local_desc.origin,
        })?;
        new_caller_locals.push(cloned_local);
        local_map.insert(callee_local, cloned_local);
    }

    program.extend_function_locals(caller_id, &new_caller_locals)?;

    // Neutralize the replaced call instruction in the arena so arena-wide scans
    // (`direct_call_count` / LTO metrics) never see an orphaned `Rvalue::Call`.
    let old_call_id = caller_block_insts[inst_idx];
    if let Some(inst) = program.instruction_mut(old_call_id) {
        inst.kind = InstructionKind::Assign {
            target: call_target,
            value: Rvalue::Use(Operand::Copy(call_target)),
        };
    }

    // Fast path: 1-block callee ending in `Return` can be spliced directly into `block_id`.
    if callee_blocks.len() == 1
        && let Some(Terminator::Return(ret_opt)) = single_block_term
    {
        let callee_inst_ids = {
            let b = program.block(callee_blocks[0]).expect("callee entry");
            program.block_instructions(b).to_vec()
        };
        let mut spliced: Vec<InstructionId> = Vec::with_capacity(
            caller_block_insts.len() + entry_inits.len() + callee_inst_ids.len() + 1,
        );
        spliced.extend_from_slice(&caller_block_insts[..inst_idx]);
        spliced.extend_from_slice(&entry_inits);
        for &cid in &callee_inst_ids {
            spliced.push(clone_instruction(program, cid, &local_map, &subst_ops)?);
        }
        if let Some(ret_op) = ret_opt {
            let mapped_ret = remap_operand(ret_op, &local_map, &subst_ops);
            let assign_ret = program.alloc_instruction(Instruction {
                kind: InstructionKind::Assign {
                    target: call_target,
                    value: Rvalue::Use(mapped_ret),
                },
                origin: call_origin,
            })?;
            spliced.push(assign_ret);
        }
        // For a fused async call, call_target is the await destination.
        let mut resume = inst_idx + 1;
        if program.function(callee_id).unwrap().kind == MirFunctionKind::Async {
            let replacement = program.instruction(old_call_id).unwrap().kind;
            program
                .instruction_mut(caller_block_insts[resume])
                .unwrap()
                .kind = replacement;
            resume += 1;
        }
        spliced.extend_from_slice(&caller_block_insts[resume..]);
        program.set_block_instructions(block_id, &spliced)?;
        return Ok(None);
    }

    // Multi-block path: split `block_id` at `inst_idx` -> `cloned_callee_blocks` -> `cont_block`.
    let cont_block = program.alloc_block(
        &caller_block_insts[inst_idx + 1..],
        caller_block_term,
        caller_block_origin,
    )?;

    let mut block_map: BTreeMap<BasicBlockId, BasicBlockId> = BTreeMap::new();
    let mut new_blocks: Vec<BasicBlockId> = Vec::with_capacity(callee_blocks.len() + 1);
    for &cb in &callee_blocks {
        let cb_origin = program.block(cb).expect("callee block").origin;
        let nb = program.alloc_block(&[], Terminator::Unreachable, cb_origin)?;
        block_map.insert(cb, nb);
        new_blocks.push(nb);
    }
    new_blocks.push(cont_block);

    for &cb in &callee_blocks {
        let (cb_insts, cb_term) = {
            let b = program.block(cb).expect("callee block");
            (program.block_instructions(b).to_vec(), b.terminator)
        };
        let mut cloned_insts = Vec::with_capacity(cb_insts.len() + 1);
        for cid in cb_insts {
            cloned_insts.push(clone_instruction(program, cid, &local_map, &subst_ops)?);
        }
        let cloned_term = match cb_term {
            Terminator::Goto(t) => Terminator::Goto(block_map[&t]),
            Terminator::Branch {
                condition,
                then_block,
                else_block,
            } => Terminator::Branch {
                condition: remap_operand(condition, &local_map, &subst_ops),
                then_block: block_map[&then_block],
                else_block: block_map[&else_block],
            },
            Terminator::SwitchEnum {
                subject,
                aggregate,
                targets,
            } => {
                let mapped_targets: Vec<BasicBlockId> = program
                    .switch_targets(targets)
                    .iter()
                    .map(|t| block_map[t])
                    .collect();
                let new_targets = program.alloc_switch_targets(&mapped_targets)?;
                Terminator::SwitchEnum {
                    subject: remap_operand(subject, &local_map, &subst_ops),
                    aggregate,
                    targets: new_targets,
                }
            }
            Terminator::Return(ret_opt) => {
                if let Some(ret_op) = ret_opt {
                    let mapped_ret = remap_operand(ret_op, &local_map, &subst_ops);
                    let assign_ret = program.alloc_instruction(Instruction {
                        kind: InstructionKind::Assign {
                            target: call_target,
                            value: Rvalue::Use(mapped_ret),
                        },
                        origin: call_origin,
                    })?;
                    cloned_insts.push(assign_ret);
                }
                Terminator::Goto(cont_block)
            }
            Terminator::Unreachable => Terminator::Unreachable,
        };
        let nb = block_map[&cb];
        program.set_block_instructions(nb, &cloned_insts)?;
        if let Some(b_mut) = program.block_mut(nb) {
            b_mut.terminator = cloned_term;
        }
    }

    let mut head_insts = Vec::with_capacity(inst_idx + entry_inits.len());
    head_insts.extend_from_slice(&caller_block_insts[..inst_idx]);
    head_insts.extend_from_slice(&entry_inits);
    program.set_block_instructions(block_id, &head_insts)?;
    if let Some(b_mut) = program.block_mut(block_id) {
        b_mut.terminator = Terminator::Goto(block_map[&callee_entry]);
    }
    program.extend_function_blocks(caller_id, &new_blocks)?;

    Ok(Some(cont_block))
}

fn clone_instruction(
    program: &mut MirProgram,
    inst_id: InstructionId,
    local_map: &BTreeMap<MirLocalId, MirLocalId>,
    subst_ops: &BTreeMap<MirLocalId, Operand>,
) -> Result<InstructionId, lpp_mir::StorageExhausted> {
    let inst = *program.instruction(inst_id).expect("instruction");
    let kind = match inst.kind {
        InstructionKind::Assign { target, value } => {
            let new_target = local_map.get(&target).copied().unwrap_or(target);
            let new_value = clone_rvalue(program, value, local_map, subst_ops)?;
            InstructionKind::Assign {
                target: new_target,
                value: new_value,
            }
        }
        InstructionKind::Store { place, value } => InstructionKind::Store {
            place: clone_place(program, place, local_map, subst_ops)?,
            value: remap_operand(value, local_map, subst_ops),
        },
    };
    program.alloc_instruction(Instruction {
        kind,
        origin: inst.origin,
    })
}

fn clone_place(
    program: &mut MirProgram,
    place_id: MirPlaceId,
    local_map: &BTreeMap<MirLocalId, MirLocalId>,
    subst_ops: &BTreeMap<MirLocalId, Operand>,
) -> Result<MirPlaceId, lpp_mir::StorageExhausted> {
    let place = *program.place(place_id).expect("place");
    let new_root = local_map.get(&place.root).copied().unwrap_or(place.root);
    let orig_projs = program.place_projections(&place).to_vec();
    let new_projs: Vec<PlaceProjection> = orig_projs
        .into_iter()
        .map(|p| match p {
            PlaceProjection::ListIndex(op) => {
                PlaceProjection::ListIndex(remap_operand(op, local_map, subst_ops))
            }
            other => other,
        })
        .collect();
    program.alloc_place(new_root, &new_projs, place.ty, place.origin)
}

fn clone_rvalue(
    program: &mut MirProgram,
    value: Rvalue,
    local_map: &BTreeMap<MirLocalId, MirLocalId>,
    subst_ops: &BTreeMap<MirLocalId, Operand>,
) -> Result<Rvalue, lpp_mir::StorageExhausted> {
    Ok(match value {
        Rvalue::Use(op) => Rvalue::Use(remap_operand(op, local_map, subst_ops)),
        Rvalue::Unary { operator, operand } => Rvalue::Unary {
            operator,
            operand: remap_operand(operand, local_map, subst_ops),
        },
        Rvalue::Binary {
            left,
            operator,
            right,
        } => Rvalue::Binary {
            left: remap_operand(left, local_map, subst_ops),
            operator,
            right: remap_operand(right, local_map, subst_ops),
        },
        Rvalue::Cast { value, target } => Rvalue::Cast {
            value: remap_operand(value, local_map, subst_ops),
            target,
        },
        Rvalue::Tuple(ops) => Rvalue::Tuple(clone_operands(program, ops, local_map, subst_ops)?),
        Rvalue::List(ops) => Rvalue::List(clone_operands(program, ops, local_map, subst_ops)?),
        Rvalue::ConstructStruct { aggregate, fields } => Rvalue::ConstructStruct {
            aggregate,
            fields: clone_operands(program, fields, local_map, subst_ops)?,
        },
        Rvalue::ConstructVariant {
            aggregate,
            variant,
            fields,
        } => Rvalue::ConstructVariant {
            aggregate,
            variant,
            fields: clone_operands(program, fields, local_map, subst_ops)?,
        },
        Rvalue::Load(place) => Rvalue::Load(clone_place(program, place, local_map, subst_ops)?),
        Rvalue::ListLen(op) => Rvalue::ListLen(remap_operand(op, local_map, subst_ops)),
        Rvalue::Call { callee, arguments } => Rvalue::Call {
            callee: remap_operand(callee, local_map, subst_ops),
            arguments: clone_operands(program, arguments, local_map, subst_ops)?,
        },
        Rvalue::Builtin { builtin, arguments } => Rvalue::Builtin {
            builtin,
            arguments: clone_operands(program, arguments, local_map, subst_ops)?,
        },
        Rvalue::Intrinsic {
            intrinsic,
            type_argument,
            arguments,
        } => Rvalue::Intrinsic {
            intrinsic,
            type_argument,
            arguments: clone_operands(program, arguments, local_map, subst_ops)?,
        },
        Rvalue::ExternalCall { .. }
        | Rvalue::MakeClosure { .. }
        | Rvalue::Await(_)
        | Rvalue::Spawn(_) => value,
    })
}

fn clone_operands(
    program: &mut MirProgram,
    range: lpp_mir::ListRange<Operand>,
    local_map: &BTreeMap<MirLocalId, MirLocalId>,
    subst_ops: &BTreeMap<MirLocalId, Operand>,
) -> Result<lpp_mir::ListRange<Operand>, lpp_mir::StorageExhausted> {
    let remapped: Vec<Operand> = program
        .operands(range)
        .iter()
        .map(|&op| remap_operand(op, local_map, subst_ops))
        .collect();
    program.alloc_operands(&remapped)
}

fn remap_operand(
    operand: Operand,
    local_map: &BTreeMap<MirLocalId, MirLocalId>,
    subst_ops: &BTreeMap<MirLocalId, Operand>,
) -> Operand {
    match operand {
        Operand::Copy(local) => {
            if let Some(&sub) = subst_ops.get(&local) {
                sub
            } else if let Some(&mapped) = local_map.get(&local) {
                Operand::Copy(mapped)
            } else {
                operand
            }
        }
        Operand::Constant(_) | Operand::Function(_) => operand,
    }
}

fn is_scalar(types: &TypeInterner, ty: TypeId) -> bool {
    matches!(
        types.kind(ty),
        TypeKind::Primitive(
            PrimitiveType::Bool
                | PrimitiveType::Int
                | PrimitiveType::Float
                | PrimitiveType::F32
                | PrimitiveType::Char
                | PrimitiveType::U8
                | PrimitiveType::U16
                | PrimitiveType::U32
                | PrimitiveType::U64
                | PrimitiveType::USize
                | PrimitiveType::I8
                | PrimitiveType::I16
                | PrimitiveType::I32
                | PrimitiveType::ISize
                | PrimitiveType::RawPtr
        ) | TypeKind::Ptr(_)
    )
}

fn is_scalar_constant(constant: Constant) -> bool {
    matches!(
        constant,
        Constant::Integer(_)
            | Constant::FloatBits(_)
            | Constant::Bool(_)
            | Constant::Character { .. }
    )
}
